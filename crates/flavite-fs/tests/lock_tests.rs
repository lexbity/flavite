//! `FileLock` behavior (windows-support spec Slice 2, D-4/R-4): in-process
//! exclusion and — the centerpiece — two-process exclusion where killing
//! the holder frees the lock with no stale-file machinery.
//!
//! The two-process test spawns this very test binary running only
//! `lock_child_holds_and_parks` (env-gated like the recovery-process
//! tests). It must pass on Linux and under Wine (Wine implements
//! `LockFileEx`); the windows-latest leg re-runs it as semantic evidence.

use flavite_fs::{FileLock, LockError};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn lock_excludes_second_handle_and_drop_releases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/instance.lock");

    // Parent directories are created by try_acquire (single caller duty).
    let lock = FileLock::try_acquire(&path).expect("first acquire");

    // A second handle in the same process conflicts (flock is per open
    // file description; LockFileEx is per handle).
    assert!(matches!(
        FileLock::try_acquire(&path),
        Err(LockError::AlreadyLocked)
    ));

    drop(lock);
    // The empty lock file persists by design; the lock does not. The
    // release is synchronous on normal filesystems, but under heavy load
    // on overlay-style mounts flock propagation can lag a tick — poll
    // briefly (the lock MUST become free promptly; production
    // try_acquire itself stays single-attempt fail-fast).
    assert!(path.exists());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match FileLock::try_acquire(&path) {
            Ok(_) => break,
            Err(LockError::AlreadyLocked) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("reacquire after drop failed: {error:?}"),
        }
    }
}

/// Child half of the two-process test: with `FLAVITE_LOCK_TEST_HOLD` set,
/// acquire that lock, signal readiness, and park (self-terminating after
/// 60 s so a panicking parent can never leak a parked process).
#[test]
fn lock_child_holds_and_parks() {
    let Some(path) = std::env::var_os("FLAVITE_LOCK_TEST_HOLD") else {
        return; // not the child run: nothing to do
    };
    let path = std::path::PathBuf::from(path);
    let _lock = FileLock::try_acquire(&path).expect("child acquires");
    if let Ok(ready) = std::env::var("FLAVITE_LOCK_TEST_READY") {
        std::fs::write(ready, b"ready").expect("ready marker");
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(0);
}

#[test]
fn lock_excludes_other_process_and_kill_frees_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("instance.lock");
    let ready = dir.path().join("ready.marker");

    let test_exe = std::env::current_exe().expect("test exe");
    let mut child = Command::new(test_exe)
        .arg("--exact")
        .arg("lock_child_holds_and_parks")
        .arg("--nocapture")
        .env("FLAVITE_LOCK_TEST_HOLD", &path)
        .env("FLAVITE_LOCK_TEST_READY", &ready)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("child spawns");

    // Wait (bounded) for the child to hold the lock.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready.exists() {
        if let Some(status) = child.try_wait().expect("child status") {
            panic!("lock child exited before holding the lock: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "lock child never signalled ready"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Held by another process: immediate AlreadyLocked, never a block.
    assert!(
        matches!(FileLock::try_acquire(&path), Err(LockError::AlreadyLocked)),
        "second process must be excluded while the child holds the lock"
    );

    // Kill the holder: the OS releases its lock; acquisition succeeds
    // promptly with no stale-lock recovery step (the FR-17 property).
    child.kill().expect("kill holder");
    child.wait().expect("holder exit");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match FileLock::try_acquire(&path) {
            Ok(_) => break,
            Err(LockError::AlreadyLocked) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("lock never freed after holder death: {error:?}"),
        }
    }
}
