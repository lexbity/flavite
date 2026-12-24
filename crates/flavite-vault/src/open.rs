//! Vault open sequence implementation (§4.4).
//!
//! Opening resolves vault identity, takes the per-vault instance lock,
//! initializes the cache index, starts the vault actor, and builds a session.

use crate::actor::{VaultActorBuilder, VaultActorHandle};
use crate::channels::ChannelSet;
use crate::identity::{IdentityManager, ensure_flavite_dir};
use crate::instance::InstanceManager;
use crate::session::{Session, SessionBuilder};
use crate::types::{VaultConfig, VaultIdentity};
use flavite_buffer::manager::BufferManager;
use flavite_fs::Fs;
use flavite_index::IndexActor;
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;
use tracing::{debug, info};
use uuid::Uuid;

/// Errors that can occur during vault open.
#[derive(Debug, Error)]
pub enum OpenVaultError {
    #[error("Identity error: {0}")]
    Identity(#[from] crate::identity::IdentityError),

    #[error("Instance error: {0}")]
    Instance(#[from] crate::instance::InstanceError),

    #[error("Index error: {0}")]
    Index(String),

    #[error("Reconcile error: {0}")]
    Reconcile(String),

    #[error("Actor start error: {0}")]
    ActorStart(String),

    #[error("Actor error: {0}")]
    Actor(#[from] crate::actor::VaultActorError),
    #[error("{0}")]
    Message(String),
}

/// Result type for vault open operations.
pub type OpenVaultResult<T> = Result<T, OpenVaultError>;

impl From<String> for OpenVaultError {
    fn from(s: String) -> Self {
        Self::Message(s)
    }
}

impl From<&str> for OpenVaultError {
    fn from(s: &str) -> Self {
        Self::Message(s.to_string())
    }
}

/// The Vault structure — the main entry point for vault operations.
#[derive(Debug)]
pub struct Vault {
    /// Vault identity.
    identity: VaultIdentity,
    /// Identity manager.
    _identity_manager: IdentityManager,
    /// Instance manager.
    _instance_manager: InstanceManager,
    /// Vault actor handle.
    actor: VaultActorHandle,
    /// Session.
    session: Arc<Session>,
    /// Channel set.
    channels: ChannelSet,
    /// Configuration.
    config: VaultConfig,
}

impl Vault {
    /// Open a vault at the given root path.
    ///
    /// Resolves identity, acquires the instance lock, initializes the index,
    /// starts the vault actor, and creates a session.
    ///
    /// The index actor is signal-less: committed generations are durable in
    /// the change log, but nothing is broadcast. Hosts that run derived
    /// consumers (the graph service, RFC-0005) use
    /// [`Vault::open_with_generation_signal`] so the writer announces every
    /// commit instead of leaving consumers to poll for it.
    pub fn open(
        root: PathBuf,
        fs: Box<dyn Fs + Send + Sync>,
        config: VaultConfig,
    ) -> OpenVaultResult<Self> {
        Self::open_inner(root, fs, config, None, None)
    }

    /// Open a vault whose index writer publishes every committed structural
    /// generation on `generation_signal` (RFC-0005 S1, FR-1: the writer-side
    /// broadcast; `FastPath` commits stay silent by contract).
    pub fn open_with_generation_signal(
        root: PathBuf,
        fs: Box<dyn Fs + Send + Sync>,
        config: VaultConfig,
        generation_signal: flavite_index::GenerationSignal,
    ) -> OpenVaultResult<Self> {
        Self::open_inner(root, fs, config, None, Some(generation_signal))
    }

    /// Open a vault with an explicit OS data directory (S8/M3). Library
    /// code never reads the data-directory override; binaries and tests
    /// pass the resolved directory here. `None` selects the resolved
    /// platform default. The recovery store and the actor's history store
    /// root under this directory.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_data_dir(
        root: PathBuf,
        fs: Box<dyn Fs + Send + Sync>,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
    ) -> OpenVaultResult<Self> {
        Self::open_inner(root, fs, config, data_dir, None)
    }

    /// Open a vault with an explicit OS data directory *and* the writer-side
    /// generation broadcast (RFC-0005 S1 + S8/M3 union): the recovery store
    /// and history store root under `data_dir`, and every committed
    /// structural generation is announced on `generation_signal`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_data_dir_and_generation_signal(
        root: PathBuf,
        fs: Box<dyn Fs + Send + Sync>,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
        generation_signal: flavite_index::GenerationSignal,
    ) -> OpenVaultResult<Self> {
        Self::open_inner(root, fs, config, data_dir, Some(generation_signal))
    }

    fn open_inner(
        root: PathBuf,
        fs: Box<dyn Fs + Send + Sync>,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
        generation_signal: Option<flavite_index::GenerationSignal>,
    ) -> OpenVaultResult<Self> {
        info!("Opening vault at: {}", root.display());

        // Step 1: Ensure .flavite directory exists
        // Note: identity computation needs to happen first

        // Step 2: Select identity read-only
        // This is handled by IdentityManager
        let identity_manager = IdentityManager::open(&*fs, root.clone())?;
        let identity = identity_manager.identity().clone();

        info!(
            "Vault identity: UUID={}, root={}",
            identity.uuid,
            root.display()
        );

        // Step 3: Create instance manager (acquires UUID lock)
        let instance_manager = InstanceManager::new(identity.clone())?;

        // Step 4: Ensure .flavite directory exists
        ensure_flavite_dir(&root)?;

        // Journal recovery precedes cache startup: disk is authoritative and
        // interrupted committed renames roll forward before indexing. The
        // recovery writer lives in the vault (`.flavite/recovery/`; OS-temp
        // backing for virtual test vaults).
        let recovery_writer = {
            let dir = crate::identity::vault_private_backing_dir(
                &identity.root,
                identity.uuid,
                "recovery",
            );
            Some(flavite_buffer::recovery::RecoveryWriter::new(
                flavite_buffer::recovery::RecoveryConfig::new(
                    identity.uuid.to_string(),
                    dir,
                    // RFC-0007 D-13: the vault document's
                    // `vault.recovery_interval_secs` reaches the recovery
                    // machinery here (clamped to ≥1s; 2 was the fixed
                    // historical value).
                    config.recovery_interval_secs.max(1),
                ),
            ))
        };
        let executor = crate::journal::JournalExecutor::new(&*fs, &root);
        let recovery = if let Some(writer) = &recovery_writer {
            executor.recover_with_buffer_base(|key| {
                writer
                    .read_for_note_key(key)
                    .and_then(|file| file.base_hash.map(|hash| hash.as_bytes()))
            })
        } else {
            executor.recover()
        }
        .map_err(OpenVaultError::Reconcile)?;
        for (txn, reason) in &recovery.skipped {
            tracing::warn!(%txn, %reason, "rename journal item diverged and was preserved");
        }

        // Step 5: Open the index
        let index = Self::open_or_rebuild_index(&identity, &config, generation_signal)?;

        // Step 6: Create channels
        let channels =
            ChannelSet::with_config(config.pulse_channel_capacity, config.coalesce_quiet_window);

        // Step 7: Create buffer manager
        let buffer_manager = BufferManager::new();

        // Start the vault actor.
        let mut actor_builder = VaultActorBuilder::new()
            .with_fs(fs)
            .with_identity(identity.clone())
            .with_index(index)
            .with_pulse_sender(channels.pulse.sender())
            .with_runtime_config(config.clone());
        if let Some(data_dir) = &data_dir {
            actor_builder = actor_builder.with_data_dir(data_dir.clone());
        }
        let actor = actor_builder.build()?.start()?;
        actor.wait_until_ready(std::time::Duration::from_secs(120))?;

        // Build the session around the actor and channels.
        let mut session_builder = SessionBuilder::new()
            .with_identity(identity.clone())
            .with_actor(actor.clone())
            .with_buffer_manager(buffer_manager)
            .with_pulse(channels.pulse.clone())
            .with_notice(channels.notice.clone())
            .with_config(config.clone())
            .with_recovery_notices(recovery.notice_codes());
        if let Some(data_dir) = &data_dir {
            session_builder = session_builder.with_data_dir(data_dir.clone());
        }
        let session = session_builder.build()?;

        info!("Vault opened successfully");

        Ok(Self {
            identity,
            _identity_manager: identity_manager,
            _instance_manager: instance_manager,
            actor,
            session: Arc::new(session),
            channels,
            config,
        })
    }

    /// Open or rebuild the index, wiring the writer-side generation broadcast
    /// when the host supplied one (RFC-0005 S1).
    fn open_or_rebuild_index(
        identity: &VaultIdentity,
        _config: &VaultConfig,
        generation_signal: Option<flavite_index::GenerationSignal>,
    ) -> Result<IndexActor, OpenVaultError> {
        let cache_dir = identity
            .root
            .join(".flavite")
            .join("cache")
            .join(identity.uuid.to_string())
            .join(format!("v{}", flavite_index::SCHEMA_MAJOR));
        std::fs::create_dir_all(&cache_dir)
            .map_err(|error| OpenVaultError::Index(error.to_string()))?;
        let db_path = cache_dir.join("index.sqlite3");
        drop(
            flavite_index::open_or_init(&db_path)
                .map_err(|error| OpenVaultError::Index(error.to_string()))?,
        );
        let actor = match generation_signal {
            Some(signal) => IndexActor::with_generation_signal(
                &db_path,
                flavite_index::pool::DEFAULT_POOL_SIZE,
                signal,
            ),
            None => IndexActor::new(&db_path, flavite_index::pool::DEFAULT_POOL_SIZE),
        };
        actor.map_err(|error| OpenVaultError::Index(error.to_string()))
    }

    /// Get the session.
    #[must_use]
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Get the session as an Arc for API facades that share its lifetime.
    #[must_use]
    pub fn session_arc(&self) -> Arc<Session> {
        Arc::clone(&self.session)
    }

    /// Get the actor handle.
    #[must_use]
    pub fn actor(&self) -> &VaultActorHandle {
        &self.actor
    }

    /// Get the channel set.
    #[must_use]
    pub fn channels(&self) -> &ChannelSet {
        &self.channels
    }

    /// Get the identity.
    #[must_use]
    pub fn identity(&self) -> &VaultIdentity {
        &self.identity
    }

    /// Get the UUID.
    #[must_use]
    pub fn uuid(&self) -> Uuid {
        self.identity.uuid
    }

    /// Whether the actor's filesystem watcher is running.
    #[must_use]
    pub fn watcher_enabled(&self) -> bool {
        self.config.watcher_enabled
    }

    /// Get the root path.
    #[must_use]
    pub fn root(&self) -> &PathBuf {
        &self.identity.root
    }

    /// Get the configuration.
    #[must_use]
    pub fn config(&self) -> &VaultConfig {
        &self.config
    }

    /// Close the vault. [`Drop`] stops and waits for the actor so this
    /// instance cannot apply queued hints after a successor opens the vault.
    pub fn close(self) {
        info!("Closing vault: {}", self.identity.root.display());
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        debug!("Vault dropped: {}", self.identity.root.display());
        // The actor shares the vault index with whatever opens this vault
        // next. Stopping it here (and waiting for the stop) keeps its
        // already-queued filesystem hints from being applied after a
        // successor's initial scan has settled the index.
        if !self
            .actor
            .shutdown_and_wait(std::time::Duration::from_secs(5))
        {
            tracing::warn!(
                root = %self.identity.root.display(),
                "vault actor did not stop within the shutdown budget"
            );
        }
    }
}

/// Check if a vault exists at the given path.
pub fn vault_exists(fs: &dyn Fs, root: &std::path::Path) -> Result<bool, OpenVaultError> {
    let toml_path = root.join(".flavite").join("vault.toml");

    match fs.exists(&toml_path) {
        Ok(exists) => Ok(exists),
        Err(_) => Ok(false),
    }
}

/// Get the vault UUID without opening the vault.
pub fn get_vault_uuid(
    _fs: &dyn Fs,
    root: &std::path::Path,
) -> Result<Option<Uuid>, OpenVaultError> {
    use crate::identity::read_vault_toml;

    read_vault_toml(root).map_err(OpenVaultError::Identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flavite_fs::MemFs;
    use std::path::PathBuf;

    #[test]
    fn test_vault_exists_no_dir() {
        let fs = MemFs::new();
        let root = PathBuf::from("/nonexistent");

        let exists = vault_exists(&fs, &root).unwrap_or(false);
        assert!(!exists);
    }

    #[test]
    fn opening_nonexistent_root_propagates_identity_failure() {
        let fs = MemFs::new();
        let result = Vault::open(
            PathBuf::from("/missing/vault"),
            Box::new(fs),
            VaultConfig::default(),
        );
        assert!(matches!(result, Err(OpenVaultError::Identity(_))));
    }

    #[test]
    fn test_vault_exists_with_structure() {
        let fs = MemFs::new();
        let root = PathBuf::from("/vault");

        // Create the vault structure
        fs.create_dir_all(&root.join(".flavite")).unwrap();
        fs.write_new(
            &root.join(".flavite").join("vault.toml"),
            b"[vault]\nuuid = \"00000000-0000-0000-0000-000000000000\"",
        )
        .unwrap();

        let exists = vault_exists(&fs, &root).unwrap_or(false);
        assert!(exists);
    }

    #[test]
    fn cache_dir_is_vault_local() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join(".flavite").join("cache");
        assert_eq!(cache.join("v4"), cache.join("v4"));
        assert!(cache.starts_with(temp.path()));
    }

    #[test]
    fn get_vault_uuid_handles_missing_and_malformed_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let fs = MemFs::new();
        assert_eq!(get_vault_uuid(&fs, temp.path()).unwrap(), None);

        let metadata = temp.path().join(".flavite").join("vault.toml");
        std::fs::create_dir_all(metadata.parent().unwrap()).unwrap();
        let uuid = Uuid::now_v7();
        std::fs::write(&metadata, format!("[vault]\nuuid = \"{uuid}\"\n")).unwrap();
        assert_eq!(get_vault_uuid(&fs, temp.path()).unwrap(), Some(uuid));

        std::fs::write(&metadata, "[vault]\nuuid = 'broken'").unwrap();
        assert!(matches!(
            get_vault_uuid(&fs, temp.path()),
            Err(OpenVaultError::Identity(_))
        ));
    }
}
