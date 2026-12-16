//! Single-instance advisory lock + focus IPC (§4.12, §4.13, R14).
//!
//! This module implements:
//! 1. Single-instance enforcement via OS-held locks (`flavite_fs::lock`;
//!    the former local advisory-lock type was deleted in spec Slice 2)
//! 2. Focus IPC mechanism (Unix socket / named pipe)
//! 3. Root guard + UUID lock ordering per §4.13
//!
//! Key guarantees:
//! - Lock artifacts live ONLY inside the vault's identity root
//!   (`.flavite/identity/`), never in OS data dirs. IPC endpoints are
//!   *derived* from the vault-local logical path (abstract socket on
//!   Linux, named pipe on Windows, short hashed socket in temp on other
//!   Unix) because filesystem socket paths are length-limited
//!   (`SUN_LEN`) — deep vault paths must still open.
//! - Advisory locks die with the process (no stale locks)
//! - Cross-machine concurrent writing is unsupported
//! - Second instance focuses first and exits

use crate::types::VaultIdentity;
use flavite_fs::{FileLock, LockError};
#[cfg(all(unix, not(target_os = "linux")))]
use std::fs;
use std::io;
#[cfg(unix)]
use std::io::{Read, Write};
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

/// Server-side focus endpoint state, both transports (spec D-8 thread +
/// channel convergence, completed in Slice 6): a dedicated thread
/// accept-loops (Unix socket / Windows named pipe) and forwards exact
/// `FOCUS` tokens into a channel drained by `check_focus`. Shutdown:
/// set the flag, wake the blocked accept/connect (self-connect on Unix,
/// `CancelIoEx` on Windows), join. On Unix the socket file is removed
/// *after* the join, in this Drop — removing it earlier (the old
/// `FocusIpc` Drop order) would strand the acceptor thread.
#[derive(Debug)]
struct ServerState {
    receiver: std::sync::Mutex<std::sync::mpsc::Receiver<String>>,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    wake_abstract: Vec<u8>,
    #[cfg(all(unix, not(target_os = "linux")))]
    wake_path: PathBuf,
    #[cfg(windows)]
    handle: usize,
}

impl Drop for ServerState {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        {
            // Wake the blocking accept with a self-connection; the thread
            // sees the shutdown flag and exits without forwarding.
            let _ = connect_abstract(&self.wake_abstract);
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let _ = std::os::unix::net::UnixStream::connect(&self.wake_path);
        }
        #[cfg(windows)]
        {
            // SAFETY: `handle` is the live pipe handle also used by the
            // server thread; CancelIoEx is thread-safe and merely
            // cancels its pending connect/read.
            unsafe {
                _ = windows_sys::Win32::System::IO::CancelIoEx(
                    self.handle as windows_sys::Win32::Foundation::HANDLE,
                    std::ptr::null_mut(),
                );
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let _ = fs::remove_file(&self.wake_path);
        }
    }
}

/// Short Unix socket endpoint for a logical IPC path (bugfix: socket
/// paths are limited to ~108 bytes (`SUN_LEN`), which deep vault paths
/// exceed — bind failed with "path must be shorter than SUN_LEN" when
/// opening such vaults). The endpoint derives deterministically from the
/// vault-local logical path, exactly like the Windows pipe name:
///
/// - Linux: an *abstract* socket (leading-NUL name) — no filesystem
///   artifact at all, kernel-scoped, dies with the process. Std's
///   Path-based bind/connect API rejects NUL-containing paths outright,
///   so bind/connect go through raw `sockaddr_un` below.
/// - Other Unix: a hashed short filename in the temp dir.
#[cfg(target_os = "linux")]
fn abstract_name_for(path: &Path) -> Vec<u8> {
    let digest = blake3::hash(path.to_string_lossy().as_bytes());
    let mut name = vec![0u8];
    name.extend_from_slice(
        format!("flavite-focus-{}", hex::encode(&digest.as_bytes()[..8])).as_bytes(),
    );
    name
}

#[cfg(all(unix, not(target_os = "linux")))]
fn socket_path_for(path: &Path) -> PathBuf {
    let digest = blake3::hash(path.to_string_lossy().as_bytes());
    let short = hex::encode(&digest.as_bytes()[..8]);
    std::env::temp_dir().join(format!("flavite-focus-{short}.sock"))
}

/// Build a `sockaddr_un` for an abstract name (leading NUL included in
/// `name`). Returns (addr, len) for bind/connect.
#[cfg(target_os = "linux")]
fn abstract_addr(name: &[u8]) -> (libc::sockaddr_un, libc::socklen_t) {
    // SAFETY: sockaddr_un is plain-old-data; zeroed is valid, fields set
    // fully below before any syscall use. `name` is ≤ 108-2 bytes by
    // construction (fixed prefix + 16 hex chars), well under sun_path.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path_capacity = addr.sun_path.len();
    let copied = name.len().min(path_capacity);
    // SAFETY: `name` outlives the copy; `sun_path` has `path_capacity`
    // bytes and `copied <= path_capacity`; the destination is writable.
    unsafe {
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            addr.sun_path.as_mut_ptr().cast::<u8>(),
            copied,
        );
    }
    let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + copied) as libc::socklen_t;
    (addr, len)
}

/// Bind an abstract stream socket and wrap it as a `UnixListener`.
#[cfg(target_os = "linux")]
fn bind_abstract(name: &[u8]) -> io::Result<std::os::unix::net::UnixListener> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain syscall with scalar args; fd closed on every error path.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let (addr, len) = abstract_addr(name);
    // SAFETY: `addr`/`len` from abstract_addr describe the abstract name;
    // the struct outlives the call.
    let rc = unsafe { libc::bind(fd, std::ptr::addr_of!(addr).cast(), len) };
    if rc != 0 {
        let error = io::Error::last_os_error();
        // SAFETY: owned fd, closed exactly once here.
        unsafe {
            _ = libc::close(fd);
        }
        return Err(error);
    }
    // SAFETY: owned fd; backlog 128 matches std's default-ish accept queue.
    if unsafe { libc::listen(fd, 128) } != 0 {
        let error = io::Error::last_os_error();
        // SAFETY: owned fd, closed exactly once here.
        unsafe {
            _ = libc::close(fd);
        }
        return Err(error);
    }
    // SAFETY: `fd` is a live, listening socket owned from here on.
    Ok(unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) })
}

/// Connect to an abstract stream socket.
#[cfg(target_os = "linux")]
fn connect_abstract(name: &[u8]) -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain syscall with scalar args; fd closed on error path.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let (addr, len) = abstract_addr(name);
    // SAFETY: see bind_abstract.
    let rc = unsafe { libc::connect(fd, std::ptr::addr_of!(addr).cast(), len) };
    if rc != 0 {
        let error = io::Error::last_os_error();
        // SAFETY: owned fd, closed exactly once here.
        unsafe {
            _ = libc::close(fd);
        }
        return Err(error);
    }
    // SAFETY: `fd` is a live connected socket owned from here on.
    Ok(unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) })
}

/// Deterministic pipe name for an IPC endpoint path:
/// `\\.\pipe\flavite-<blake3(path)[..8] hex>`. Both ends derive it from
/// the same vault-local path (itself UUID-derived), so no API change is
/// needed for the Windows transport.
#[cfg(windows)]
fn pipe_name_for(path: &Path) -> String {
    let digest = blake3::hash(path.to_string_lossy().as_bytes());
    format!(r"\\.\pipe\flavite-{}", hex::encode(&digest.as_bytes()[..8]))
}

/// IPC mechanism for focusing the first instance.
///
/// On Unix: Unix domain socket at `path`.
/// On Windows: named pipe (name derived from `path`, see `pipe_name_for`;
/// the path itself is not a filesystem endpoint there).
///
/// The message is simply "FOCUS" to bring the first instance to the front.
#[derive(Debug)]
pub struct FocusIpc {
    /// The path to the IPC endpoint.
    path: PathBuf,
    /// Whether this is the server (first instance).
    is_server: bool,
    /// Server state (server only; both transports share the
    /// thread + channel shape).
    server: Option<ServerState>,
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

    /// Create a server endpoint (Unix): bind the socket and spawn the
    /// acceptor thread. The listener is blocking; shutdown wakes it via
    /// a self-connect (see `ServerState` Drop).
    #[cfg(unix)]
    fn create_server(path: PathBuf) -> InstanceResult<Self> {
        // Bind the derived short endpoint (never the logical path — it
        // can exceed SUN_LEN for deep vaults).
        #[cfg(target_os = "linux")]
        let listener = bind_abstract(&abstract_name_for(&path))?;
        #[cfg(all(unix, not(target_os = "linux")))]
        let listener = {
            let endpoint = socket_path_for(&path);
            let _ = fs::remove_file(&endpoint);
            std::os::unix::net::UnixListener::bind(&endpoint)?
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_shutdown = shutdown.clone();
        let thread = std::thread::Builder::new()
            .name("flavite-focus-sock".into())
            .spawn(move || {
                while !thread_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _addr)) => {
                            if thread_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                                break;
                            }
                            // Read to EOF (client closes after writing),
                            // capped: anything beyond the token is ignored
                            // by the exact-equality check below.
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 64];
                            loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&chunk[..n]);
                                        if buf.len() > 64 {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            if buf == b"FOCUS" {
                                let _ = tx.send("FOCUS".to_string());
                            }
                        }
                        Err(_) => {
                            if thread_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                }
                // `listener` drops here, at thread exit.
            })
            .map_err(InstanceError::Io)?;
        Ok(Self {
            path: path.clone(),
            is_server: true,
            server: Some(ServerState {
                receiver: std::sync::Mutex::new(rx),
                shutdown,
                thread: Some(thread),
                #[cfg(target_os = "linux")]
                wake_abstract: abstract_name_for(&path),
                #[cfg(all(unix, not(target_os = "linux")))]
                wake_path: socket_path_for(&path),
            }),
        })
    }

    /// Create a client endpoint.
    #[cfg(unix)]
    fn create_client(path: PathBuf) -> InstanceResult<Self> {
        Ok(Self {
            path,
            is_server: false,
            server: None,
        })
    }

    /// Create the Windows named-pipe server: creates the pipe, spawns the
    /// accept thread. The pipe accepts one instance at a time (max
    /// instances = 1): a second server in the same vault fails creation,
    /// which the UUID lock already prevents in production.
    #[cfg(windows)]
    fn create_server(path: PathBuf) -> InstanceResult<Self> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        };
        let name = pipe_name_for(&path);
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated and outlives the call; null
        // security attributes are valid.
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                0,
                0,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error().into());
        }
        let handle_usize = handle as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_shutdown = shutdown.clone();
        let thread = std::thread::Builder::new()
            .name("flavite-focus-pipe".into())
            .spawn(move || {
                use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
                use windows_sys::Win32::Storage::FileSystem::ReadFile;
                use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};
                const ERROR_PIPE_CONNECTED: i32 = 535;
                // SAFETY: the thread is the handle's sole I/O user from
                // here to the close at exit; Drop only cancels I/O.
                let handle = handle_usize as HANDLE;
                while !thread_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                    // SAFETY: live owned pipe handle; null overlapped is
                    // valid for a PIPE_WAIT synchronous pipe.
                    let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
                    if connected == 0 {
                        let code = io::Error::last_os_error().raw_os_error();
                        if code != Some(ERROR_PIPE_CONNECTED) {
                            if thread_shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            continue;
                        }
                    }
                    let mut buf = [0u8; 64];
                    let mut read: u32 = 0;
                    // SAFETY: `buf` is writable and outlives the call.
                    let ok = unsafe {
                        ReadFile(
                            handle,
                            buf.as_mut_ptr(),
                            buf.len() as u32,
                            &mut read,
                            std::ptr::null_mut(),
                        )
                    };
                    // Only the exact protocol token is forwarded — pipe
                    // contents are never trusted beyond this equality.
                    if ok != 0 && read == 5 && &buf[..5] == b"FOCUS" {
                        let _ = tx.send("FOCUS".to_string());
                    }
                    // SAFETY: valid on a connected pipe instance.
                    unsafe {
                        _ = DisconnectNamedPipe(handle);
                    }
                }
                // SAFETY: sole owner closes exactly once at thread exit.
                unsafe {
                    _ = CloseHandle(handle);
                }
            })
            .map_err(InstanceError::Io)?;
        Ok(Self {
            path,
            is_server: true,
            server: Some(ServerState {
                receiver: std::sync::Mutex::new(rx),
                shutdown,
                thread: Some(thread),
                handle: handle_usize,
            }),
        })
    }

    /// Create a client endpoint (Windows: stateless; the pipe is
    /// contacted at `send_focus` time).
    #[cfg(windows)]
    fn create_client(path: PathBuf) -> InstanceResult<Self> {
        Ok(Self {
            path,
            is_server: false,
            server: None,
        })
    }

    /// Windows client: connect to the named pipe (retrying briefly on
    /// `ERROR_PIPE_BUSY`, mapping `ERROR_FILE_NOT_FOUND` to the typed
    /// no-instance refusal) and write the exact `FOCUS` token.
    #[cfg(windows)]
    fn send_focus_pipe(path: &Path) -> InstanceResult<()> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, WriteFile};
        use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        const ERROR_PIPE_BUSY: i32 = 231;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const OPEN_EXISTING: u32 = 3;
        let name = pipe_name_for(path);
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        let mut handle = INVALID_HANDLE_VALUE;
        for _attempt in 0..5 {
            // SAFETY: `wide` is NUL-terminated and outlives the call.
            handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                break;
            }
            match io::Error::last_os_error().raw_os_error() {
                Some(ERROR_FILE_NOT_FOUND) => {
                    return Err(InstanceError::IpcConnectionFailed(
                        "No existing instance".to_string(),
                    ));
                }
                Some(ERROR_PIPE_BUSY) => {
                    // SAFETY: `wide` outlives the call.
                    unsafe {
                        _ = WaitNamedPipeW(wide.as_ptr(), 50);
                    }
                }
                _ => return Err(io::Error::last_os_error().into()),
            }
        }
        if handle == INVALID_HANDLE_VALUE {
            return Err(InstanceError::IpcConnectionFailed(
                "pipe busy: no existing instance accepted the connection".to_string(),
            ));
        }
        let mut written: u32 = 0;
        // SAFETY: `handle` is a live connected pipe; buffer outlives call.
        let ok = unsafe {
            WriteFile(
                handle,
                b"FOCUS".as_ptr(),
                5,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        let write_error = (ok == 0).then(io::Error::last_os_error);
        // SAFETY: owned handle, closed exactly once here.
        unsafe {
            _ = CloseHandle(handle);
        }
        match write_error {
            None => Ok(()),
            Some(error) => Err(InstanceError::IpcConnectionFailed(format!(
                "IPC write failed: {error}"
            ))),
        }
    }

    /// Send a focus message to the first instance.
    pub fn send_focus(&self) -> InstanceResult<()> {
        if self.is_server {
            return Err(InstanceError::IpcConnectionFailed(
                "Server cannot send to itself".to_string(),
            ));
        }

        #[cfg(target_os = "linux")]
        {
            let mut socket = connect_abstract(&abstract_name_for(&self.path)).map_err(|error| {
                // No listener on an abstract name surfaces as ECONNREFUSED
                // (ENOENT on some kernels) — either means no instance.
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) {
                    InstanceError::IpcConnectionFailed("No existing instance".to_string())
                } else {
                    InstanceError::Io(error)
                }
            })?;
            socket.write_all(b"FOCUS")?;
            Ok(())
        }

        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let mut socket = std::os::unix::net::UnixStream::connect(&socket_path_for(&self.path))
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        InstanceError::IpcConnectionFailed("No existing instance".to_string())
                    } else {
                        InstanceError::Io(error)
                    }
                })?;
            socket.write_all(b"FOCUS")?;
            Ok(())
        }

        #[cfg(windows)]
        {
            Self::send_focus_pipe(&self.path)
        }
    }

    /// Check for incoming focus messages (non-blocking): drains the
    /// server thread's channel. Both transports converge here — the
    /// acceptor thread owns all blocking I/O.
    pub fn check_focus(&self) -> InstanceResult<Vec<String>> {
        if !self.is_server {
            return Ok(vec![]);
        }
        match &self.server {
            Some(server) => {
                let receiver = server.receiver.lock().unwrap();
                let mut messages = Vec::new();
                while let Ok(message) = receiver.try_recv() {
                    messages.push(message);
                }
                Ok(messages)
            }
            None => Ok(vec![]),
        }
    }
}

// No `Drop for FocusIpc`: endpoint cleanup (Unix socket-file removal)
// happens in `ServerState::drop` AFTER the acceptor thread joins —
// removing the socket file first would strand a blocked accept().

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

        // Existence is proven by connecting on every platform: the Unix
        // endpoint is a derived short name (abstract socket on Linux —
        // its logical path may not exist as a file at all and can exceed
        // SUN_LEN), and both transports map not-found to the same typed
        // "No existing instance" refusal.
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
/// only a currently-held OS lock counts, probed via `lock_is_held`.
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
