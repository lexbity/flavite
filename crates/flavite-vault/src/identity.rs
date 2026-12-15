//! Vault identity and registry management (D2, §4.13, §4.16.2).
//!
//! This module implements the vault UUID system with the following guarantees:
//!
//! 1. `vault.toml` is authoritative when well-formed and present.
//! 2. When absent, the per-root registry in OS data reconstructs the SAME UUID.
//! 3. Identity selection happens before any vault mutation.
//! 4. Both root guard and UUID lock are held for Session lifetime.
//! 5. Path reuse alone never authorizes attaching old recovery to unrelated notes.

use crate::types::VaultIdentity;
use directories::ProjectDirs;
use flavite_fs::{FileLock, Fs, LockError};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

/// Directory name for Flavite's vault-local identity store.
const IDENTITY_DIR: &str = "identity";

/// Subdirectory for vault registries.
const VAULTS_DIR: &str = "vaults";

/// Subdirectory for root ownership guards.
const ROOTS_DIR: &str = "roots";

/// File name for vault identity in the vault.
const VAULT_TOML: &str = "vault.toml";

/// File name for UUID instance lock.
const UUID_LOCK: &str = "instance.lock";

/// Registry entry for a vault binding.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RegistryEntry {
    /// The vault UUID.
    pub uuid: Uuid,
    /// The native root key (canonical path identity, §4.16.2).
    pub root_key: Vec<u8>,
    /// The display root path.
    pub root_path: String,
    /// Timestamp when this entry was created.
    pub created_at: i64,
    /// Timestamp when this entry was last accessed.
    pub accessed_at: i64,
}

impl RegistryEntry {
    /// Create a new registry entry.
    #[must_use]
    pub fn new(uuid: Uuid, root_key: Vec<u8>, root_path: String) -> Self {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        Self {
            uuid,
            root_key,
            root_path,
            created_at: now,
            accessed_at: now,
        }
    }
}

/// Errors related to vault identity.
#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("FS error: {0}")]
    Fs(#[from] flavite_fs::FsError),

    #[error("No project directories available")]
    NoProjectDirs,

    #[error("Root ownership guard acquisition failed: {0}")]
    RootGuardFailed(String),

    #[error("UUID lock acquisition failed: {0}")]
    UuidLockFailed(String),

    #[error("Vault TOML parse error: {0}")]
    TomlParseError(String),

    #[error("Vault TOML is malformed: {0}")]
    MalformedToml(String),

    #[error("UUID mismatch: expected {expected}, found {found}")]
    UuidMismatch { expected: Uuid, found: Uuid },

    #[error("Root key mismatch: registry entry for different root")]
    RootKeyMismatch,

    #[error("Action required: {0}")]
    ActionRequired(&'static str),

    #[error("Vault identity already exists with different binding")]
    ConflictingBinding,
}

/// Type alias for identity results.
pub type IdentityResult<T> = Result<T, IdentityError>;

/// Resolve the OS data directory for Flavite's one deliberate
/// device-local exception: the "last opened vault" app-launch memory
/// (`user_state::UserStateKind::AppLaunch`). Everything else — identity,
/// locks, operation keys, history, recovery, index cache, logs, encoding
/// hints — lives inside the vault under `.flavite/`, so a vault is
/// self-contained by design.
///
/// Explicit plumbing (M3): libraries NEVER read the environment. The binary
/// boundary (`flavite-app` / `flavite-cli`) resolves the data-directory
/// override before spawning threads and passes it in explicitly. When
/// `explicit` is `None`, the platform default from `ProjectDirs` is used —
/// the former environment branch is deleted, so this crate holds no
/// environment read at all.
///
/// The explicit path must be absolute; relative overrides are rejected
/// (the same validation the former environment branch applied).
pub fn resolve_data_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        if path.is_absolute() {
            return Some(path.to_path_buf());
        }
        return None;
    }
    ProjectDirs::from("com", "flavite", "Flavite").map(|p| p.data_dir().to_path_buf())
}

/// The vault-local identity root: `<vault>/.flavite/identity`. All
/// identity state (per-root registry, root guards, UUID locks, instance
/// IPC) lives here so no configuration escapes the vault.
#[must_use]
pub fn vault_identity_root(vault_root: &Path) -> PathBuf {
    vault_root.join(".flavite").join(IDENTITY_DIR)
}

/// Resolve the OS-addressable backing directory for one private vault
/// store (`recovery`, `operations`, `userstate`, …). Normally this is
/// `<vault>/.flavite/<sub>`. When the vault root is not addressable by
/// the OS filesystem (virtual in-memory test vaults), the store falls
/// back to an OS-temp backing keyed by the root and the vault UUID so the
/// private stores keep working without cross-vault collisions; production
/// vaults are always vault-local.
#[must_use]
pub fn vault_private_backing_dir(vault_root: &Path, uuid: uuid::Uuid, sub: &str) -> PathBuf {
    let dir = vault_root.join(".flavite").join(sub);
    if std::fs::create_dir_all(&dir).is_ok() {
        return dir;
    }
    let digest = blake3::hash(vault_root.to_string_lossy().as_bytes());
    let key = hex::encode(&digest.as_bytes()[..8]);
    let fallback = std::env::temp_dir()
        .join("flavite-backing")
        .join(key)
        .join(uuid.to_string())
        .join(sub);
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

fn registry_path_in(identity_root: &Path, root_key: &[u8]) -> PathBuf {
    identity_root
        .join(VAULTS_DIR)
        .join(format!("{}.toml", hex::encode(root_key)))
}

/// Get the path to the root ownership guard inside the vault identity root.
pub fn root_guard_path(vault_root: &Path, root_key: &[u8]) -> PathBuf {
    root_guard_path_in(&vault_identity_root(vault_root), root_key)
}

fn root_guard_path_in(identity_root: &Path, root_key: &[u8]) -> PathBuf {
    identity_root
        .join(ROOTS_DIR)
        .join(format!("{}.lock", hex::encode(root_key)))
}

/// Get the path to the UUID instance lock inside the vault identity root.
pub fn uuid_lock_path(vault_root: &Path, uuid: Uuid) -> PathBuf {
    uuid_lock_path_in(&vault_identity_root(vault_root), uuid)
}

fn uuid_lock_path_in(identity_root: &Path, uuid: Uuid) -> PathBuf {
    identity_root
        .join(VAULTS_DIR)
        .join(uuid.to_string())
        .join(UUID_LOCK)
}

/// The path to the focus-IPC endpoint inside the vault identity root
/// (`<vault>/.flavite/identity/vaults/<uuid>/instance.ipc`).
#[must_use]
pub fn instance_ipc_path(vault_root: &Path, uuid: Uuid) -> PathBuf {
    vault_identity_root(vault_root)
        .join(VAULTS_DIR)
        .join(uuid.to_string())
        .join("instance.ipc")
}

/// Get the path to the vault.toml in a vault directory.
fn vault_toml_path(vault_root: &Path) -> PathBuf {
    vault_root.join(".flavite").join(VAULT_TOML)
}

/// Compute a canonical root key for a path (§4.16.2).
///
/// This uses the native filesystem identity (volume + native file ID) to
/// create a stable key that survives path renames.
pub fn compute_root_key(fs: &dyn Fs, root: &Path) -> IdentityResult<Vec<u8>> {
    let metadata = fs.metadata(root)?;

    // Create a key from volume_id + native_id
    let mut key = Vec::with_capacity(16);
    key.extend_from_slice(&metadata.volume_id.to_le_bytes());
    key.extend_from_slice(&metadata.native_id.to_le_bytes());

    Ok(key)
}

/// Read the vault UUID from vault.toml if it exists and is well-formed.
pub fn read_vault_toml(vault_root: &Path) -> IdentityResult<Option<Uuid>> {
    let toml_path = vault_toml_path(vault_root);

    if !toml_path.exists() {
        return Ok(None);
    }

    let contents = fs::read_to_string(&toml_path).map_err(IdentityError::Io)?;

    let value: toml::Value =
        toml::from_str(&contents).map_err(|e| IdentityError::TomlParseError(e.to_string()))?;

    let uuid_str = value
        .get("vault")
        .and_then(|v| v.get("uuid"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| IdentityError::MalformedToml("Missing vault.uuid".to_string()))?;

    Uuid::parse_str(uuid_str)
        .map(Some)
        .map_err(|e| IdentityError::MalformedToml(e.to_string()))
}

/// Write the vault UUID to vault.toml.
fn write_vault_toml(vault_root: &Path, uuid: Uuid) -> IdentityResult<()> {
    let toml_path = vault_toml_path(vault_root);

    // Create .flavite directory if it doesn't exist
    if let Some(parent) = toml_path.parent() {
        fs::create_dir_all(parent).map_err(IdentityError::Io)?;
    }

    let contents = format!("[vault]\nuuid = \"{uuid}\"\n");
    fs::write(&toml_path, contents).map_err(IdentityError::Io)?;

    Ok(())
}

fn read_registry_entry_in(
    data_dir: &Path,
    root_key: &[u8],
) -> IdentityResult<Option<RegistryEntry>> {
    read_registry_entry_path(&registry_path_in(data_dir, root_key))
}

fn read_registry_entry_path(path: &Path) -> IdentityResult<Option<RegistryEntry>> {
    if !path.exists() {
        return Ok(None);
    }

    let contents = fs::read_to_string(path).map_err(IdentityError::Io)?;

    let entry: RegistryEntry =
        toml::from_str(&contents).map_err(|e| IdentityError::TomlParseError(e.to_string()))?;

    Ok(Some(entry))
}

fn write_registry_entry_in(
    data_dir: &Path,
    root_key: &[u8],
    entry: &RegistryEntry,
) -> IdentityResult<()> {
    write_registry_entry_path(&registry_path_in(data_dir, root_key), entry)
}

fn write_registry_entry_path(path: &Path, entry: &RegistryEntry) -> IdentityResult<()> {
    // Create parent directories if needed
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(IdentityError::Io)?;
    }

    let contents = toml::to_string(entry)
        .map_err(|e| IdentityError::Io(std::io::Error::other(e.to_string())))?;

    fs::write(path, contents).map_err(IdentityError::Io)?;

    Ok(())
}

/// A guard for root ownership.
///
/// This prevents multiple processes from operating on the same root path
/// simultaneously. The lock is OS-held (`flock`/`LockFileEx` via
/// [`FileLock`]): it excludes other open handles immediately, and process
/// death — including a crash — releases it with no stale-lock recovery
/// needed (windows-support spec D-4). The empty lock file persists.
#[derive(Debug)]
pub struct RootGuard {
    root_key: Vec<u8>,
    _lock: FileLock,
}

impl RootGuard {
    /// Acquire a root guard for the given root path. The lock lives
    /// inside the vault's own identity root (`.flavite/identity/roots/`).
    pub fn acquire(fs: &dyn Fs, root: &Path) -> IdentityResult<Self> {
        let root_key = compute_root_key(fs, root)?;
        let path = root_guard_path(root, &root_key);
        Self::acquire_at(root_key, path)
    }

    fn acquire_at(root_key: Vec<u8>, path: PathBuf) -> IdentityResult<Self> {
        let lock = FileLock::try_acquire(&path).map_err(|error| match error {
            LockError::AlreadyLocked => IdentityError::RootGuardFailed(format!(
                "root guard already held by another process: {}",
                path.display()
            )),
            LockError::Io(io) => IdentityError::RootGuardFailed(format!(
                "Failed to acquire root guard at {}: {}",
                path.display(),
                io
            )),
        })?;

        Ok(Self {
            root_key,
            _lock: lock,
        })
    }

    /// Get the root key.
    #[must_use]
    pub fn root_key(&self) -> &[u8] {
        &self.root_key
    }
}

/// A guard for UUID instance lock.
///
/// This prevents multiple processes from operating on the same vault UUID
/// simultaneously. OS-held via [`FileLock`] (spec D-4): a crashed holder's
/// lock is released by the OS, so the FR-17 crash-recovery property needs
/// no PID file, no staleness heuristic, and no steal race.
#[derive(Debug)]
pub struct UuidGuard {
    uuid: Uuid,
    _lock: FileLock,
}

impl UuidGuard {
    /// Acquire a UUID guard for the given UUID, rooted at the vault's
    /// identity root (`.flavite/identity/vaults/<uuid>/instance.lock`).
    pub fn acquire(vault_root: &Path, uuid: Uuid) -> IdentityResult<Self> {
        let path = uuid_lock_path(vault_root, uuid);
        Self::acquire_at(uuid, path)
    }

    fn acquire_at(uuid: Uuid, path: PathBuf) -> IdentityResult<Self> {
        let lock = FileLock::try_acquire(&path).map_err(|error| match error {
            LockError::AlreadyLocked => IdentityError::UuidLockFailed(
                "UUID lock already held by another process".to_string(),
            ),
            LockError::Io(io) => IdentityError::UuidLockFailed(format!(
                "Failed to acquire UUID lock at {}: {}",
                path.display(),
                io
            )),
        })?;

        Ok(Self { uuid, _lock: lock })
    }

    /// Get the UUID.
    #[must_use]
    pub fn uuid(&self) -> Uuid {
        self.uuid
    }
}

/// Identity manager for vaults.
///
/// This manages the selection and persistence of vault identities according to
/// §4.13: acquire root guard → select identity read-only → acquire UUID lock
/// → persist identity/binding → start watcher + recover journals → open cache.
#[derive(Debug)]
pub struct IdentityManager {
    /// The vault identity.
    identity: VaultIdentity,
    /// Root ownership guard.
    _root_guard: RootGuard,
    /// UUID instance lock.
    _uuid_guard: UuidGuard,
}

impl IdentityManager {
    /// Open a vault with the given root path.
    ///
    /// This follows the startup sequence from §4.13:
    /// 1. Resolve the selected root
    /// 2. Acquire its root guard (vault-local, `.flavite/identity/roots`)
    /// 3. Read vault.toml and registry without mutation
    /// 4. Select identity in memory
    /// 5. Acquire the UUID lock (vault-local)
    /// 6. Verify and persist identity/binding
    pub fn open(fs: &dyn Fs, root: PathBuf) -> IdentityResult<Self> {
        let canonical_root = fs.canonicalize(&root)?;
        let identity_root = vault_identity_root(&canonical_root);
        Self::open_in_identity_dir(fs, canonical_root, &identity_root)
    }

    fn open_in_identity_dir(
        fs: &dyn Fs,
        canonical_root: PathBuf,
        identity_root: &Path,
    ) -> IdentityResult<Self> {
        // Step 2: Acquire root guard
        let root_key = compute_root_key(fs, &canonical_root)?;
        let root_guard = RootGuard::acquire_at(
            root_key.clone(),
            root_guard_path_in(identity_root, &root_key),
        )?;

        // Step 3: Read vault.toml and registry
        let root_key = root_guard.root_key().to_vec();
        let toml_uuid = read_vault_toml(&canonical_root)?;
        let registry_entry = read_registry_entry_in(identity_root, &root_key)?;

        // Step 4: Select identity in memory
        let uuid = match (toml_uuid, registry_entry) {
            // Both present: must match
            (Some(toml_uuid), Some(registry_entry)) => {
                if toml_uuid == registry_entry.uuid {
                    toml_uuid
                } else {
                    // Different UUIDs at the same path — conflict
                    return Err(IdentityError::ConflictingBinding);
                }
            }
            // Only TOML present: use it
            (Some(uuid), None) => uuid,
            // Only registry present: use it
            (None, Some(entry)) => entry.uuid,
            // Neither present: generate new UUID
            (None, None) => Uuid::now_v7(),
        };

        // Step 5: Acquire UUID lock. The OS-held lock attempt IS the
        // liveness check: held by anyone (including this process's other
        // open handles) → AlreadyLocked → typed refusal; free (never held,
        // released, or released by holder death) → acquired.
        let uuid_lock_path = uuid_lock_path_in(identity_root, uuid);
        let uuid_guard = UuidGuard::acquire_at(uuid, uuid_lock_path)?;

        // Step 6: Persist identity/binding
        // Write vault.toml
        write_vault_toml(&canonical_root, uuid)?;

        // Write/update registry
        let entry =
            RegistryEntry::new(uuid, root_key.clone(), canonical_root.display().to_string());
        write_registry_entry_in(identity_root, &root_key, &entry)?;

        let identity = VaultIdentity::new(uuid, canonical_root, root_key);

        Ok(Self {
            identity,
            _root_guard: root_guard,
            _uuid_guard: uuid_guard,
        })
    }

    /// Get the vault identity.
    #[must_use]
    pub fn identity(&self) -> &VaultIdentity {
        &self.identity
    }

    /// Get a mutable reference to the vault identity.
    #[must_use]
    pub fn identity_mut(&mut self) -> &mut VaultIdentity {
        &mut self.identity
    }

    /// Get the UUID.
    #[must_use]
    pub fn uuid(&self) -> Uuid {
        self.identity.uuid
    }

    /// Get the root path.
    #[must_use]
    pub fn root(&self) -> &PathBuf {
        &self.identity.root
    }

    /// Get the root key.
    #[must_use]
    pub fn root_key(&self) -> &[u8] {
        &self.identity.root_key
    }
}

/// Create the .flavite directory structure in a vault.
pub fn ensure_flavite_dir(vault_root: &Path) -> IdentityResult<()> {
    let flavite_dir = vault_root.join(".flavite");
    let journal_dir = flavite_dir.join("journal");

    fs::create_dir_all(&flavite_dir).map_err(IdentityError::Io)?;
    fs::create_dir_all(&journal_dir).map_err(IdentityError::Io)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ReconcileSummary, Version};

    #[test]
    fn test_compute_root_key() {
        // This is a basic test - real filesystem identity testing
        // requires actual filesystem support
        // For now, we just verify the function doesn't panic

        // We can't easily test this without a real filesystem
        // but we can at least check the structure
        use flavite_fs::MemFs;
        let fs = MemFs::new();
        fs.create_dir_all(Path::new("/vault")).unwrap();
        let key = compute_root_key(&fs, Path::new("/vault")).unwrap();
        assert_eq!(key.len(), 16);
        assert!(matches!(
            compute_root_key(&fs, Path::new("/missing")),
            Err(IdentityError::Fs(_))
        ));
    }

    #[test]
    fn vault_toml_read_write_and_directory_setup_cover_invalid_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert_eq!(read_vault_toml(root).unwrap(), None);
        let uuid = Uuid::now_v7();
        write_vault_toml(root, uuid).unwrap();
        assert_eq!(read_vault_toml(root).unwrap(), Some(uuid));
        ensure_flavite_dir(root).unwrap();
        assert!(root.join(".flavite/journal").is_dir());

        let path = vault_toml_path(root);
        fs::write(&path, "not toml = [").unwrap();
        assert!(matches!(
            read_vault_toml(root),
            Err(IdentityError::TomlParseError(_))
        ));
        fs::write(&path, "[other]\nvalue = 1\n").unwrap();
        assert!(matches!(
            read_vault_toml(root),
            Err(IdentityError::MalformedToml(_))
        ));
        fs::write(&path, "[vault]\nuuid = 'not-a-uuid'\n").unwrap();
        assert!(matches!(
            read_vault_toml(root),
            Err(IdentityError::MalformedToml(_))
        ));
    }

    #[test]
    fn test_vault_identity() {
        let uuid = Uuid::now_v7();
        let root = PathBuf::from("/test/vault");
        let root_key = vec![1, 2, 3, 4];

        let identity = VaultIdentity::new(uuid, root.clone(), root_key.clone());

        assert_eq!(identity.uuid, uuid);
        assert_eq!(identity.root, root);
        assert_eq!(identity.root_key, root_key);
    }

    #[test]
    fn test_version() {
        let v1 = Version::from_values(1, 100);
        assert_eq!(v1.epoch.value(), 1);
        assert_eq!(v1.generation.value(), 100);

        let v2 = v1.next_generation();
        assert_eq!(v2.epoch.value(), 1);
        assert_eq!(v2.generation.value(), 101);

        let v3 = v1.new_epoch();
        assert_eq!(v3.epoch.value(), 2);
        assert_eq!(v3.generation.value(), 0);
    }

    #[test]
    fn test_reconcile_summary() {
        let summary = ReconcileSummary::new(5, 3, 2);
        assert_eq!(summary.added, 5);
        assert_eq!(summary.changed, 3);
        assert_eq!(summary.removed, 2);
        assert_eq!(summary.total(), 10);
        assert!(!summary.is_empty());

        let empty = ReconcileSummary::default();
        assert!(empty.is_empty());
    }

    #[test]
    fn atomic_version_load_store_increment_and_epoch_reset() {
        use std::sync::atomic::Ordering;

        let version = crate::types::AtomicVersion::default();
        assert_eq!(version.load(Ordering::SeqCst), Version::from_values(0, 0));
        version.store(Version::from_values(4, 9), Ordering::SeqCst);
        assert_eq!(
            version.increment_generation(Ordering::SeqCst),
            Version::from_values(4, 9)
        );
        assert_eq!(version.load(Ordering::SeqCst), Version::from_values(4, 10));
        assert_eq!(
            version.new_epoch(Ordering::SeqCst),
            Version::from_values(5, 0)
        );
        assert_eq!(version.load(Ordering::SeqCst), Version::from_values(5, 0));
    }

    #[test]
    fn identity_selection_persists_and_rejects_conflicting_bindings() {
        let vault = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = vault.path().to_path_buf();
        let fs = flavite_fs::OsFs::new();
        let identity_root = data.path().join("identity");

        let first =
            IdentityManager::open_in_identity_dir(&fs, root.clone(), &identity_root).unwrap();
        let uuid = first.uuid();
        let root_key = first.root_key().to_vec();
        drop(first);

        let reopened =
            IdentityManager::open_in_identity_dir(&fs, root.clone(), &identity_root).unwrap();
        assert_eq!(reopened.uuid(), uuid);
        assert_eq!(reopened.root(), &root);
        drop(reopened);

        let registry = registry_path_in(&identity_root, &root_key);
        let conflicting = RegistryEntry::new(Uuid::now_v7(), root_key, root.display().to_string());
        write_registry_entry_path(&registry, &conflicting).unwrap();
        assert!(matches!(
            IdentityManager::open_in_identity_dir(&fs, root, &identity_root),
            Err(IdentityError::ConflictingBinding)
        ));
    }

    #[test]
    fn identity_selection_uses_single_source_and_rejects_existing_uuid_lock() {
        let fs = flavite_fs::OsFs::new();

        let toml_vault = tempfile::tempdir().unwrap();
        let toml_data = tempfile::tempdir().unwrap();
        let toml_identity = toml_data.path().join("identity");
        let toml_uuid = Uuid::now_v7();
        ensure_flavite_dir(toml_vault.path()).unwrap();
        write_vault_toml(toml_vault.path(), toml_uuid).unwrap();
        let opened = IdentityManager::open_in_identity_dir(
            &fs,
            toml_vault.path().to_path_buf(),
            &toml_identity,
        )
        .unwrap();
        assert_eq!(opened.uuid(), toml_uuid);
        drop(opened);

        let registry_vault = tempfile::tempdir().unwrap();
        let registry_data = tempfile::tempdir().unwrap();
        let registry_identity = registry_data.path().join("identity");
        let root_key = compute_root_key(&fs, registry_vault.path()).unwrap();
        let registry_uuid = Uuid::now_v7();
        let entry = RegistryEntry::new(
            registry_uuid,
            root_key.clone(),
            registry_vault.path().display().to_string(),
        );
        write_registry_entry_in(&registry_identity, &root_key, &entry).unwrap();
        let opened = IdentityManager::open_in_identity_dir(
            &fs,
            registry_vault.path().to_path_buf(),
            &registry_identity,
        )
        .unwrap();
        assert_eq!(opened.uuid(), registry_uuid);
        drop(opened);

        let locked_vault = tempfile::tempdir().unwrap();
        let locked_data = tempfile::tempdir().unwrap();
        let locked_identity = locked_data.path().join("identity");
        let locked_uuid = Uuid::now_v7();
        ensure_flavite_dir(locked_vault.path()).unwrap();
        write_vault_toml(locked_vault.path(), locked_uuid).unwrap();
        let root_key = compute_root_key(&fs, locked_vault.path()).unwrap();
        let lock = uuid_lock_path_in(&locked_identity, locked_uuid);
        // An OS-held UUID lock excludes a second opener (single-writer);
        // dropping the holder admits the next opener — crash recovery is
        // the OS releasing the lock at process death, no PID/staleness
        // machinery (spec D-4; behaviorally supersedes the old PID-file
        // stale/foreign cases).
        let holder = UuidGuard::acquire_at(locked_uuid, lock).expect("hold uuid lock");
        assert!(matches!(
            IdentityManager::open_in_identity_dir(
                &fs,
                locked_vault.path().to_path_buf(),
                &locked_identity
            ),
            Err(IdentityError::UuidLockFailed(_))
        ));
        // The failed open unwound its root guard: it is reacquirable (the
        // empty lock FILE persists now — only the held lock meant anything).
        let _root = RootGuard::acquire_at(
            root_key.clone(),
            root_guard_path_in(&locked_identity, &root_key),
        )
        .expect("root guard released by failed open");
        drop(_root);
        drop(holder);
        let recovered = IdentityManager::open_in_identity_dir(
            &fs,
            locked_vault.path().to_path_buf(),
            &locked_identity,
        )
        .expect("lock free after holder drops");
        drop(recovered);
    }
}
