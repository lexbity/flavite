//! Tests for OsFs - the real filesystem implementation

use flavite_fs::fs::{Fs, FsError};
use flavite_fs::os::OsFs;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use tempfile::tempdir;

#[test]
fn os_fs_new() {
    let _fs = OsFs::new();
    // Just verify it creates without panic
}

#[test]
fn os_fs_exists() {
    let fs = OsFs::new();

    // Test with a file that exists
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");
    std::fs::write(&test_file, b"content").unwrap();

    assert!(fs.exists(&test_file).unwrap());

    // Test with a file that doesn't exist
    let nonexistent = temp_dir.path().join("nonexistent.txt");
    assert!(!fs.exists(&nonexistent).unwrap());
}

#[test]
fn os_fs_read_write() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");

    // Write and read
    fs.write_new(&test_file, b"hello").unwrap();
    let content = fs.read_if_exists(&test_file).unwrap();
    assert_eq!(content, Some(b"hello".to_vec()));
}

#[test]
fn os_fs_metadata() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");

    std::fs::write(&test_file, b"hello").unwrap();

    let meta = fs.metadata(&test_file).unwrap();
    assert_eq!(meta.size, 5);
    assert!(!meta.is_dir);
    assert!(!meta.is_symlink);
}

#[test]
fn os_fs_create_dir_all() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let nested = temp_dir.path().join("a/b/c");

    fs.create_dir_all(&nested).unwrap();
    assert!(nested.exists());
}

#[test]
fn os_fs_remove() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");

    std::fs::write(&test_file, b"content").unwrap();
    assert!(test_file.exists());

    fs.remove(&test_file).unwrap();
    assert!(!test_file.exists());
}

#[test]
fn os_fs_remove_not_found() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let nonexistent = temp_dir.path().join("nonexistent.txt");

    let result = fs.remove(&nonexistent);
    assert!(matches!(result, Err(FsError::NotFound(_))));
}

#[test]
fn os_fs_rename_replace() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let from = temp_dir.path().join("from.txt");
    let to = temp_dir.path().join("to.txt");

    std::fs::write(&from, b"from content").unwrap();

    fs.rename_replace(&from, &to).unwrap();

    assert!(!from.exists());
    assert!(to.exists());

    let content = std::fs::read(&to).unwrap();
    assert_eq!(content, b"from content");
}

/// Rename-over replaces the destination *name*: a pre-existing hardlink
/// alias keeps the old bytes. True for Unix rename(2) and for Windows
/// ReplaceFileW alike (spec D-9) — the save path relies on the name, not
/// the inode, changing atomically.
#[test]
fn os_fs_rename_replace_over_existing_preserves_hardlink_alias_bytes() {
    let fs = OsFs::new();
    let dir = tempdir().unwrap();
    let from = dir.path().join("from.txt");
    let to = dir.path().join("to.txt");
    let alias = dir.path().join("alias.txt");
    std::fs::write(&from, b"new bytes").unwrap();
    std::fs::write(&to, b"old bytes").unwrap();
    std::fs::hard_link(&to, &alias).unwrap();

    fs.rename_replace(&from, &to).unwrap();

    assert_eq!(std::fs::read(&to).unwrap(), b"new bytes");
    assert_eq!(
        std::fs::read(&alias).unwrap(),
        b"old bytes",
        "hardlink alias retains the displaced object"
    );
}

/// Behavioral sharing test: a destination held open with share-denied
/// must surface `SharingViolation`. Ignored until the windows-latest leg
/// (Slice 8): Wine permits open-file replacement that NTFS denies, so
/// running it under Wine would assert the *wrong* platform's semantics.
/// The error-code classification itself is unit-tested in `os_win`.
#[cfg(windows)]
#[test]
#[ignore = "needs windows-latest (Slice 8): Wine permits open-file replace that NTFS denies"]
fn rename_replace_over_exclusively_open_dest_is_sharing_violation() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::CreateFileW;

    fn wide(path: &Path) -> Vec<u16> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        wide
    }

    let fs = OsFs::new();
    let dir = tempdir().unwrap();
    let from = dir.path().join("from.txt");
    let to = dir.path().join("to.txt");
    std::fs::write(&from, b"new").unwrap();
    std::fs::write(&to, b"old").unwrap();

    // Hold the destination exclusively: share mode 0, write access.
    // SAFETY: `wide` is NUL-terminated and outlives the call; the handle
    // is closed before the assertions below.
    let handle = unsafe {
        CreateFileW(
            wide(&to).as_ptr(),
            0x4000_0000, // GENERIC_WRITE
            0,           // share nothing
            std::ptr::null(),
            3, // OPEN_EXISTING
            0,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(handle, INVALID_HANDLE_VALUE, "exclusive open must succeed");

    let result = fs.rename_replace(&from, &to);

    // SAFETY: `handle` is the live exclusive handle opened above.
    unsafe {
        _ = CloseHandle(handle);
    }
    assert!(
        matches!(result, Err(FsError::SharingViolation(_))),
        "expected SharingViolation, got {result:?}"
    );
    assert_eq!(std::fs::read(&to).unwrap(), b"old", "dest untouched");
}

#[test]
fn os_fs_read_dir() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();

    // Create some files
    std::fs::write(temp_dir.path().join("file1.txt"), b"1").unwrap();
    std::fs::write(temp_dir.path().join("file2.txt"), b"2").unwrap();
    std::fs::create_dir(temp_dir.path().join("subdir")).unwrap();

    let entries = fs.read_dir(temp_dir.path()).unwrap();
    assert_eq!(entries.len(), 3); // file1.txt, file2.txt, subdir

    let file_names: Vec<_> = entries.iter().map(|e| e.name.to_string_lossy()).collect();
    assert!(file_names.contains(&"file1.txt".into()));
    assert!(file_names.contains(&"file2.txt".into()));
    assert!(file_names.contains(&"subdir".into()));
}

#[test]
fn os_fs_validate_in_root() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();

    let root = temp_dir.path();

    // Create a file to validate
    let valid = root.join("file.txt");
    std::fs::write(&valid, b"content").unwrap();

    // Valid path within root
    fs.validate_in_root(root, &valid).unwrap();

    // Invalid path escaping root
    let invalid = Path::new("/etc/passwd");
    let result = fs.validate_in_root(root, invalid);
    assert!(matches!(result, Err(FsError::PathEscape(_))));
}

#[test]
fn os_fs_validate_in_root_accepts_not_yet_created_targets() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let root = temp_dir.path();

    // note.create validates the target before the file exists: the leaf may
    // be missing (and its parent directory too) while containment still holds.
    fs.validate_in_root(root, &root.join("zz test.md")).unwrap();
    fs.validate_in_root(root, &root.join("nested/dir/note.md"))
        .unwrap();

    // A missing leaf reached through a symlinked ancestor keeps std
    // resolution semantics: the symlink is resolved first, then `..` — the
    // resulting candidate escapes the root and must be refused.
    #[cfg(unix)]
    {
        let outside = temp_dir.path().parent().unwrap().to_path_buf();
        let link = root.join("link");
        std::os::unix::fs::symlink(outside, &link).unwrap();
        let result = fs.validate_in_root(root, &link.join("../escaped.md"));
        assert!(matches!(result, Err(FsError::PathEscape(_))));

        // The same missing leaf *inside* the symlinked directory is also
        // outside the root.
        let result = fs.validate_in_root(root, &link.join("escaped.md"));
        assert!(matches!(result, Err(FsError::PathEscape(_))));
    }

    // A `..` that escapes the root is refused on every platform (the
    // parent exists, so canonicalization resolves it out of the root).
    let result = fs.validate_in_root(root, &root.join("../escaped.md"));
    assert!(matches!(result, Err(FsError::PathEscape(_))));

    // A `..` on a *missing* component chain: on Unix the kernel cannot
    // resolve through the missing component, so containment is unprovable
    // and refused. Windows std canonicalize normalizes `..` lexically
    // (GetFullPathName semantics) before existence checks, so the same
    // path provably lands at `<root>/escaped.md` — inside — and is
    // accepted. Both outcomes are sound; the security invariant (never
    // accept an escape) is the cross-platform case above.
    #[cfg(unix)]
    {
        let result = fs.validate_in_root(root, &root.join("missing/../escaped.md"));
        assert!(matches!(result, Err(FsError::PathEscape(_))));
    }
    #[cfg(windows)]
    {
        fs.validate_in_root(root, &root.join("missing/../escaped.md"))
            .unwrap();
        // …while a missing chain that climbs *above* the root still escapes:
        let result = fs.validate_in_root(root, &root.join("missing/../../escaped.md"));
        assert!(matches!(result, Err(FsError::PathEscape(_))));
    }
}

#[test]
fn os_fs_canonicalize() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();

    let target = temp_dir.path().join("target.txt");
    std::fs::write(&target, b"content").unwrap();

    #[cfg(unix)]
    {
        let link = temp_dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let canonical = fs.canonicalize(&link).unwrap();
        assert!(canonical.exists());
    }
    // No symlink privilege assumed on Windows: canonicalizing a real file
    // must still yield an existing absolute path.
    #[cfg(windows)]
    {
        let canonical = fs.canonicalize(&target).unwrap();
        assert!(canonical.is_absolute());
        assert!(canonical.exists());
    }
}

#[test]
fn os_fs_resolve_symlink() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();

    let target = temp_dir.path().join("target.txt");
    std::fs::write(&target, b"content").unwrap();

    #[cfg(unix)]
    {
        let link = temp_dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let resolved = fs.resolve_symlink(&link).unwrap();
        assert!(resolved.exists());
    }
    #[cfg(windows)]
    {
        // A non-link file resolves to itself (canonical form).
        let resolved = fs.resolve_symlink(&target).unwrap();
        assert!(resolved.exists());
        assert_eq!(resolved, fs.canonicalize(&target).unwrap());
    }
}

#[test]
fn os_fs_write_new_creates_file() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");

    // Write a new file
    fs.write_new(&test_file, b"content").unwrap();

    // Verify it was created
    assert!(test_file.exists());
    let content = std::fs::read(&test_file).unwrap();
    assert_eq!(content, b"content");
}

#[test]
fn os_fs_read_capped() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");

    std::fs::write(&test_file, b"hello world").unwrap();

    // Read with cap larger than file
    let content = fs.read_capped(&test_file, 100).unwrap();
    assert_eq!(content, b"hello world");

    // Read with exact cap
    let content = fs.read_capped(&test_file, 11).unwrap();
    assert_eq!(content, b"hello world");
}

#[test]
fn os_fs_read_capped_too_large() {
    let fs = OsFs::new();
    let temp_dir = tempdir().unwrap();
    let test_file = temp_dir.path().join("test.txt");

    std::fs::write(&test_file, b"hello world").unwrap();

    // Try to read with cap smaller than file
    let result = fs.read_capped(&test_file, 5);
    assert!(matches!(result, Err(FsError::ReadTooLarge { .. })));
}

#[test]
fn os_fs_encode_decode_path_key() {
    let fs = OsFs::new();
    let path = Path::new("test/file.txt");

    let key = fs.encode_path_key(path).unwrap();
    let decoded = fs.decode_path_key(&key).unwrap();

    assert_eq!(decoded, path);
}

#[test]
fn os_fs_encode_path_key_invalid() {
    let fs = OsFs::new();

    // Try to encode an absolute path
    let result = fs.encode_path_key(Path::new("/absolute/path"));
    assert!(matches!(result, Err(FsError::InvalidPath(_))));

    // Try to encode a path with parent traversal
    let result = fs.encode_path_key(Path::new("../escape"));
    assert!(matches!(result, Err(FsError::InvalidPath(_))));
}

#[test]
fn os_fs_encode_path_key_rejects_portable_path_hazards_and_normalizes_nfc() {
    let fs = OsFs::new();
    for path in [
        "notes/a.md:stream",
        "\\\\?\\C:\\vault\\note.md",
        "notes~1.md",
        "CON.txt",
        "NUL",
        "COM1.log",
        "LPT9.log",
        "trailing.",
        "trailing ",
        "../escape.md",
    ] {
        assert!(fs.encode_path_key(Path::new(path)).is_err(), "{path:?}");
    }
    let key = fs
        .encode_path_key(Path::new("cafe\u{301}/note.md"))
        .unwrap();
    assert_eq!(fs.decode_path_key(&key).unwrap(), Path::new("café/note.md"));
}

#[cfg(unix)]
#[test]
fn os_fs_path_key_never_collapses_non_utf8_bytes() {
    use std::os::unix::ffi::OsStringExt;
    let path = PathBuf::from(std::ffi::OsString::from_vec(vec![
        b'n', b'o', b't', b'e', 0xff,
    ]));
    assert!(OsFs::new().encode_path_key(&path).is_err());
}

/// Native identity (spec D-3): stable across calls, non-zero, identical
/// for a hardlink alias of the same file, distinct for a different file.
/// Runs on every platform through the same assertions; on Windows the
/// pair comes from `GetFileInformationByHandle`, on Unix from `stat`.
#[test]
fn native_file_identity_is_stable_nonzero_and_alias_equal() {
    let fs = OsFs::new();
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.txt");
    let other = dir.path().join("b.txt");
    std::fs::write(&file, b"a").unwrap();
    std::fs::write(&other, b"b").unwrap();
    let alias = dir.path().join("a-alias.txt");
    std::fs::hard_link(&file, &alias).unwrap();

    let meta = fs.metadata(&file).unwrap();
    assert_ne!(
        meta.volume_id, 0,
        "volume id must be real, not the (0,0) fallback"
    );
    assert_ne!(
        meta.native_id, 0,
        "native id must be real, not the (0,0) fallback"
    );

    // Stable across calls, and the public helper agrees with metadata().
    let again = fs.metadata(&file).unwrap();
    assert_eq!(
        (meta.volume_id, meta.native_id),
        (again.volume_id, again.native_id)
    );
    let helper = OsFs::file_identity(&file).unwrap();
    assert_eq!(helper, (meta.volume_id, meta.native_id));

    // Hardlink alias ⇒ identical pair; distinct file ⇒ distinct native id.
    let via_alias = fs.metadata(&alias).unwrap();
    assert_eq!(
        (meta.volume_id, meta.native_id),
        (via_alias.volume_id, via_alias.native_id)
    );
    let distinct = fs.metadata(&other).unwrap();
    assert_ne!(meta.native_id, distinct.native_id);

    // Directories have identities too (root keys are computed on them).
    let dir_meta = fs.metadata(dir.path()).unwrap();
    assert_ne!(dir_meta.native_id, 0);
    assert_ne!(dir_meta.native_id, meta.native_id);
}

/// `file_identity` errors on a missing path (the graph-service stale-handle
/// signal, B-13) instead of returning a comfortable fiction.
#[test]
fn file_identity_errors_for_missing_path() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("gone.txt");
    assert!(OsFs::file_identity(&missing).is_err());
}

/// Windows directory flush honesty (spec D-5 step 1): the result is `Ok`
/// (flush succeeded) or `FsyncUnsupported` (real NTFS refuses directory
/// flushes — probe evidence) — never another error, never a panic, never
/// fake success. Behavioral strength is Slice 8's windows-leg job.
#[cfg(windows)]
#[test]
fn fsync_dir_windows_is_honest() {
    let fs = OsFs::new();
    let dir = tempdir().unwrap();
    match fs.fsync_dir(dir.path()) {
        Ok(()) | Err(FsError::FsyncUnsupported(_)) => {}
        Err(other) => panic!("fsync_dir must be Ok or FsyncUnsupported, got {other:?}"),
    }
    // A missing directory is NotFound on every platform.
    let missing = dir.path().join("no-such-dir");
    assert!(matches!(fs.fsync_dir(&missing), Err(FsError::NotFound(_))));
}

#[test]
fn os_fs_rename_no_replace_never_clobbers_the_destination() {
    let dir = tempdir().unwrap();
    let fs = OsFs::new();
    let from = dir.path().join("staged");
    let to = dir.path().join("target");
    std::fs::write(&from, b"new bytes").unwrap();
    std::fs::write(&to, b"old bytes").unwrap();

    let error = fs.rename_no_replace(&from, &to).unwrap_err();
    assert!(matches!(error, FsError::AlreadyExists(_)));
    assert_eq!(std::fs::read(&to).unwrap(), b"old bytes");
    assert_eq!(std::fs::read(&from).unwrap(), b"new bytes");

    let fresh = dir.path().join("fresh");
    fs.rename_no_replace(&from, &fresh).unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(), b"new bytes");
    assert!(!from.exists(), "the primitive is a rename, not a link");

    assert!(matches!(
        fs.rename_no_replace(&from, &fresh).unwrap_err(),
        FsError::NotFound(_)
    ));
}

#[test]
fn os_fs_concurrent_no_replace_creators_have_exactly_one_winner() {
    use std::sync::Arc;
    let dir = tempdir().unwrap();
    let target = dir.path().join("contested");
    let fs = Arc::new(OsFs::new());
    let winner = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut handles = Vec::new();
    for index in 0..8 {
        let fs = Arc::clone(&fs);
        let winner = Arc::clone(&winner);
        let target = target.clone();
        let staged = dir.path().join(format!("stage-{index}"));
        std::fs::write(&staged, format!("bytes {index}")).unwrap();
        handles.push(std::thread::spawn(move || {
            if fs.rename_no_replace(&staged, &target).is_ok() {
                winner.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(
        winner.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one creator installs the name"
    );
}
