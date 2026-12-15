//! Single-instance advisory lock + focus IPC (§4.12, §4.13, R14).
//!
//! This module implements:
//! 1. Single-instance enforcement via OS-held locks (`flavite_fs::lock`;
//!    the former local advisory-lock type was deleted in spec Slice 2)
//! 2. Focus IPC mechanism (Unix socket / named pipe)
//! 3. Root guard + UUID lock ordering per §4.13
//!
//! Key guarantees:
//! - Lock and IPC artifacts live ONLY inside the vault's identity root
//!   (`.flavite/identity/`), never in OS data dirs
//! - Advisory locks die with the process (no stale locks)
//! - Cross-machine concurrent writing is unsupported
//! - Second instance focuses first and exits

use crate::types::VaultIdentity;
use flavite_fs::{FileLock, LockError};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Errors related to instance management.
#[derive(Debug, Error)]
pub enum InstanceError {
    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("No project directories available")]
    NoProjectDirs,

    #[error("Lock file already exists — another instance is running")]
    AlreadyLocked,

    #[error("Failed to create lock file: {0}")]
    LockCreationFailed(String),

    #[error("IPC connection failed: {0}")]
    IpcConnectionFailed(String),

    #[error("IPC write failed: {0}")]
    IpcWriteFailed(String),

    #[error("Root key computation failed")]
    RootKeyError,

    #[error("UUID lock path unavailable")]
    UuidLockPathUnavailable,

    #[error("Root guard path unavailable")]
    RootGuardPathUnavailable,

    #[error("Another instance is running with different root")]
    DifferentRootInstance,
}

/// Type alias for instance results.
pub type InstanceResult<T> = Result<T, InstanceError>;

/// IPC mechanism for focusing the first instance.
///
/// On Unix: Unix domain socket.
/// On Windows: Named pipe.
///
/// The message is simply "FOCUS" to bring the first instance to the front.
#[derive(Debug)]
pub struct FocusIpc {
    /// The path to the IPC endpoint.
    path: PathBuf,
    /// Whether this is the server (first instance).
    is_server: bool,
    #[cfg(unix)]
    /// For Unix: server socket listener.
    _server: Option<std::os::unix::net::UnixListener>,
    #[cfg(windows)]
    /// For Windows: named pipe.
    _pipe: Option<windows_sys::HANDLE>,
}

impl FocusIpc {
    /// Create a new IPC endpoint.
    ///
    /// If `is_server` is true, this instance will listen for focus messages.
    /// If `is_server` is false, this instance will try to send a focus message.
    pub fn new(path: PathBuf, is_server: bool) -> InstanceResult<Self> {
        if is_server {
            Self::create_server(path)
        } else {
            Self::create_client(path)
        }
    }

    /// Create a server endpoint.
    #[cfg(unix)]
    fn create_server(path: PathBuf) -> InstanceResult<Self> {
        // Remove any existing socket file
        let _ = fs::remove_file(&path);

        // Create the socket
        let listener = std::os::unix::net::UnixListener::bind(&path)?;

        // Set non-blocking mode for the listener
        listener.set_nonblocking(true)?;

        Ok(Self {
            path,
            is_server: true,
            _server: Some(listener),
        })
    }

    /// Create a client endpoint.
    #[cfg(unix)]
    fn create_client(path: PathBuf) -> InstanceResult<Self> {
        Ok(Self {
            path,
            is_server: false,
            _server: None,
        })
    }

    /// Send a focus message to the first instance.
    pub fn send_focus(&self) -> InstanceResult<()> {
        if self.is_server {
            return Err(InstanceError::IpcConnectionFailed(
                "Server cannot send to itself".to_string(),
            ));
        }

        #[cfg(unix)]
        {
            let mut socket = std::os::unix::net::UnixStream::connect(&self.path)?;
            socket.write_all(b"FOCUS")?;
            Ok(())
        }

        #[cfg(windows)]
        {
            // Placeholder for Windows
            Err(InstanceError::IpcConnectionFailed(
                "Windows IPC not yet implemented".to_string(),
            ))
        }
    }

    /// Check for incoming focus messages (non-blocking).
    pub fn check_focus(&self) -> InstanceResult<Vec<String>> {
        if !self.is_server {
            return Ok(vec![]);
        }

        #[cfg(unix)]
        {
            if let Some(listener) = &self._server {
                let mut messages = Vec::new();

                loop {
                    match listener.accept() {
                        Ok((mut stream, _addr)) => {
                            let mut buf = [0u8; 1024];
                            match stream.read(&mut buf) {
                                Ok(n) if n > 0 => {
                                    let msg = String::from_utf8_lossy(&buf[..n]).to_string();
                                    if msg == "FOCUS" {
                                        messages.push(msg);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            break;
                        }
                        Err(_) => {
                            break;
                        }
                    }
                }

                Ok(messages)
            } else {
                Ok(vec![])
            }
        }

        #[cfg(windows)]
        {
            Ok(vec![])
        }
    }
}

impl Drop for FocusIpc {
    fn drop(&mut self) {
        // Clean up the IPC endpoint
        let _ = fs::remove_file(&self.path);
    }
}

/// Single-instance manager.
///
/// This manages the focus IPC mechanism according to §4.12, §4.13.
/// Locks (root guard and UUID lock) are managed separately by IdentityManager.
#[derive(Debug)]
pub struct InstanceManager {
    /// Focus IPC endpoint (server).
    focus_ipc: FocusIpc,
    /// The vault identity.
    identity: VaultIdentity,
}

impl InstanceManager {
    /// Create a new instance manager.
    ///
    /// Locks are managed by IdentityManager. This only manages the focus IPC.
    pub fn new(identity: VaultIdentity) -> InstanceResult<Self> {
        // Create focus IPC (vault-local, `<vault>/.flavite/identity/vaults/`).
        let ipc_path = crate::identity::instance_ipc_path(&identity.root, identity.uuid);
        let focus_ipc = FocusIpc::new(ipc_path, true)?;

        Ok(Self {
            focus_ipc,
            identity,
        })
    }

    /// Try to focus an existing instance.
    ///
    /// Returns Ok if focus was sent, Err if no existing instance.
    pub fn try_focus_existing(identity: &VaultIdentity) -> InstanceResult<()> {
        let ipc_path = crate::identity::instance_ipc_path(&identity.root, identity.uuid);

        // Check if IPC endpoint exists
        if !ipc_path.exists() {
            return Err(InstanceError::IpcConnectionFailed(
                "No existing instance".to_string(),
            ));
        }

        let ipc = FocusIpc::new(ipc_path, false)?;
        ipc.send_focus()
    }

    /// Check for focus messages.
    pub fn check_focus(&self) -> InstanceResult<Vec<String>> {
        self.focus_ipc.check_focus()
    }

    /// Get the identity.
    #[must_use]
    pub fn identity(&self) -> &VaultIdentity {
        &self.identity
    }
}

/// Whether `path` is currently held under an OS file lock.
///
/// Probing *is* a lock attempt: free ⇒ acquired and immediately released
/// on drop (`false`); held ⇒ `AlreadyLocked` (`true`). This has two
/// documented consequences (spec Slice 2):
/// - it creates the (empty) lock file when absent — benign, the guards
///   create it on open anyway;
/// - there is a benign race: the holder may exit between probe and the
///   caller's next action. Callers MUST treat `false` as "not running at
///   probe time", never as a reservation (acquiring the real guard is the
///   reservation). On unexpected I/O errors we cannot prove freedom, so
///   we fall back to mere file presence (the pre-D-4 heuristic).
fn lock_is_held(path: &Path) -> bool {
    match FileLock::try_acquire(path) {
        Ok(_) => false,
        Err(LockError::AlreadyLocked) => true,
        Err(LockError::Io(_)) => path.exists(),
    }
}

/// Check if an instance is already running for a vault.
///
/// Lock *presence* means nothing since D-4 (empty lock files persist);
/// only a currently-held OS lock counts, probed via [`lock_is_held`].
pub fn is_instance_running(identity: &VaultIdentity) -> bool {
    // Check UUID lock (vault-local identity root).
    if lock_is_held(&crate::identity::uuid_lock_path(
        &identity.root,
        identity.uuid,
    )) {
        return true;
    }

    // Check root guard (vault-local identity root).
    if lock_is_held(&crate::identity::root_guard_path(
        &identity.root,
        &identity.root_key,
    )) {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn lock_probe_reflects_held_and_released() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("test.lock");

        // Nothing held: probe is free (and creates the empty lock file).
        assert!(!lock_is_held(&lock_path));
        let lock = FileLock::try_acquire(&lock_path).unwrap();
        assert!(lock_is_held(&lock_path), "held lock is reported held");

        drop(lock);
        // Released: probe free again; the empty file persists by design.
        assert!(!lock_is_held(&lock_path));
        assert!(lock_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn focus_ipc_client_failure_and_lock_cleanup_paths() {
        let dir = tempdir().unwrap();
        let socket = dir.path().join("focus.sock");
        let client = FocusIpc::new(socket.clone(), false).unwrap();
        assert!(client.check_focus().unwrap().is_empty());
        assert!(client.send_focus().is_err());
        drop(client);
        assert!(!socket.exists());

        let lock_path = dir.path().join("nested/instance.lock");
        let lock = FileLock::try_acquire(&lock_path).unwrap();
        assert!(lock_is_held(&lock_path));
        drop(lock);
        assert!(!lock_is_held(&lock_path));
    }

    #[test]
    fn root_guard_path_is_vault_local_and_stable() {
        let identity = VaultIdentity::new(
            uuid::Uuid::now_v7(),
            PathBuf::from("/vault"),
            vec![0, 1, 0xfe],
        );
        assert!(matches!(
            InstanceManager::try_focus_existing(&identity),
            Err(InstanceError::IpcConnectionFailed(_)) | Err(InstanceError::NoProjectDirs)
        ));
        let path = crate::identity::root_guard_path(&identity.root, &identity.root_key);
        assert!(path.starts_with(Path::new("/vault/.flavite/identity")));
        assert!(path.ends_with("0001fe.lock"));
    }
}
