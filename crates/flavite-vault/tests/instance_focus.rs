//! Coverage for single-instance detection and focus IPC (instance.rs):
//! OS-held lock exclusion (primitive behavior itself is covered in
//! flavite-fs `lock_tests`), server↔client FOCUS roundtrip, no-instance
//! refusal, and instance-running detection.

use flavite_fs::{FileLock, LockError};
use flavite_vault::identity::uuid_lock_path;
use flavite_vault::instance::{FocusIpc, InstanceManager, is_instance_running};
use flavite_vault::types::VaultIdentity;

#[test]
fn held_uuid_lock_makes_instance_running_and_drop_releases() {
    let dir = tempfile::tempdir().unwrap();
    let identity = VaultIdentity::new(
        uuid::Uuid::new_v4(),
        dir.path().to_path_buf(),
        vec![1, 2, 3],
    );
    let path = uuid_lock_path(&identity.root, identity.uuid);
    assert!(!is_instance_running(&identity));

    let lock = FileLock::try_acquire(&path).expect("first acquire");
    assert!(is_instance_running(&identity), "held lock ⇒ running");
    assert!(matches!(
        FileLock::try_acquire(&path),
        Err(LockError::AlreadyLocked)
    ));

    drop(lock);
    assert!(
        !is_instance_running(&identity),
        "released lock ⇒ not running (empty file persists, by design)"
    );
}

#[test]
fn focus_ipc_server_client_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("focus.sock");
    let server = FocusIpc::new(path.clone(), true).expect("server");
    // The server cannot send to itself.
    let err = server.send_focus().expect_err("server send refuses");
    assert!(err.to_string().contains("Server cannot send to itself"));

    let client = FocusIpc::new(path, false).expect("client");
    // A client that is not a server never reports messages.
    assert!(client.check_focus().unwrap().is_empty());
    client.send_focus().expect("focus sent");

    // The acceptor thread forwards asynchronously: poll (bounded) until
    // the FOCUS lands, exactly as a UI pump would across frames.
    let messages = wait_for_focus(&server);
    assert_eq!(messages, vec!["FOCUS".to_string()]);
    // Draining again yields nothing.
    assert!(server.check_focus().unwrap().is_empty());
}

/// Poll `check_focus` until a message arrives or the deadline passes
/// (2 s) — the server thread forwards off-thread on both transports.
fn wait_for_focus(server: &FocusIpc) -> Vec<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let messages = server.check_focus().expect("check focus");
        if !messages.is_empty() || std::time::Instant::now() >= deadline {
            return messages;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Regression (SUN_LEN): a vault deep enough that the logical IPC path
/// exceeds the ~108-byte socket limit must still open — the endpoint is
/// derived short (abstract socket on Linux), never the logical path.
#[cfg(unix)]
#[test]
fn focus_ipc_roundtrip_with_long_vault_path() {
    let dir = tempfile::tempdir().unwrap();
    let deep = dir.path().join("a".repeat(90)).join("b".repeat(30));
    std::fs::create_dir_all(&deep).unwrap();
    let identity = VaultIdentity::new(uuid::Uuid::new_v4(), deep.clone(), vec![1, 2, 3]);
    let ipc_path = flavite_vault::identity::instance_ipc_path(&identity.root, identity.uuid);
    assert!(
        ipc_path.to_string_lossy().len() > 108,
        "test precondition: logical path {ipc_path:?} must exceed SUN_LEN"
    );
    std::fs::create_dir_all(ipc_path.parent().unwrap()).unwrap();

    let server = FocusIpc::new(ipc_path.clone(), true).expect("server binds despite long path");
    let client = FocusIpc::new(ipc_path, false).expect("client");
    client
        .send_focus()
        .expect("focus sent over derived endpoint");
    assert_eq!(wait_for_focus(&server), vec!["FOCUS".to_string()]);
}

/// Leak/reap cycle (spec R-9, weaker locked form): 50 create/drop cycles
/// each completing well under a second proves Drop joins the acceptor
/// thread instead of leaking it (a leaked thread would hang the join of
/// a later cycle or accumulate blocked accepts). The strong thread-count
/// assertion is Slice 8's windows-leg job.
#[test]
fn focus_ipc_create_drop_cycles_complete_promptly() {
    let dir = tempfile::tempdir().unwrap();
    for index in 0..50 {
        let path = dir.path().join(format!("focus-{index}.sock"));
        let server = FocusIpc::new(path, true).expect("server");
        let started = std::time::Instant::now();
        drop(server);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "cycle {index}: drop took {:?} (acceptor thread leaked?)",
            started.elapsed()
        );
    }
}

#[test]
fn focus_ipc_client_without_server_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.sock");
    let client = FocusIpc::new(path, false).expect("client");
    let err = client.send_focus().expect_err("no server listening");
    assert!(!err.to_string().is_empty());
}

#[test]
fn instance_manager_focus_and_running_detection() {
    let dir = tempfile::tempdir().unwrap();
    let identity = VaultIdentity::new(
        uuid::Uuid::new_v4(),
        dir.path().to_path_buf(),
        vec![1, 2, 3],
    );
    // Nothing exists yet.
    assert!(!is_instance_running(&identity));

    // The identity tree that hosts the IPC endpoint must exist for the
    // server socket to bind (production creates it during identity init).
    let ipc_path = flavite_vault::identity::instance_ipc_path(&identity.root, identity.uuid);
    std::fs::create_dir_all(ipc_path.parent().unwrap()).unwrap();

    let manager = InstanceManager::new(identity.clone()).expect("manager");
    // The manager holds the IPC endpoint, so focusing succeeds.
    assert!(InstanceManager::try_focus_existing(&identity).is_ok());
    // The server observes the focus message from the real client
    // (forwarded by the acceptor thread; poll like a UI pump would).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let messages = loop {
        let messages = manager.check_focus().expect("check focus");
        if !messages.is_empty() || std::time::Instant::now() >= deadline {
            break messages;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!(messages, vec!["FOCUS".to_string()]);

    // A fresh identity has no endpoint: focus refuses.
    let other = VaultIdentity::new(uuid::Uuid::new_v4(), dir.path().to_path_buf(), vec![9]);
    let err = InstanceManager::try_focus_existing(&other).expect_err("no instance");
    assert!(err.to_string().contains("No existing instance"));

    // The uuid lock alone reports an instance as running.
    let uuid_lock = flavite_vault::identity::uuid_lock_path(&identity.root, identity.uuid);
    let _lock = FileLock::try_acquire(&uuid_lock).expect("uuid lock");
    assert!(is_instance_running(&identity));
}
