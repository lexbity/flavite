//! Vault-local operation keys (RFC-0006 §6.9/§6.4).
//!
//! Checksums detect corruption but do not authenticate a plan. Before the
//! first applicable plan is sealed, the vault creates a random 256-bit
//! vault operation key in the vault's private `.flavite/operations/`
//! directory — inside the vault, never in OS data dirs. Keyed BLAKE3
//! authenticates the plan digest, selection revision, native root/vault
//! binding, engine version and every log record's sequence/previous
//! authenticator. The key never appears in vault metadata, logs, worker
//! IPC or default exports; a lost/corrupt key for unresolved local jobs
//! produces a quarantine, never silent regeneration.

use std::path::{Path, PathBuf};

/// Authenticator length (32 bytes).
pub const TAG_LEN: usize = 32;

/// The private key file name under `.<vault>/.flavite/operations`.
const KEY_FILE: &str = "key.bin";

/// Devices the domain-separated authenticator tag domain.
const DOMAIN_V1: &[u8] = b"flavite-op-v1";

/// The device/vault operation key.
#[derive(Debug, Clone)]
pub struct OperationKey {
    raw: [u8; 32],
}

impl OperationKey {
    /// Compute a keyed BLAKE3 tag over `domain || payload`.
    #[must_use]
    pub fn tag(&self, domain: &[u8], payload: &[u8]) -> [u8; 32] {
        let mut data = Vec::with_capacity(domain.len() + payload.len());
        data.extend_from_slice(domain);
        data.extend_from_slice(payload);
        *blake3::keyed_hash(&self.raw, &data).as_bytes()
    }

    /// Keyed tag over the whole-record authenticator chain.
    #[must_use]
    pub fn record_tag(&self, previous: &[u8; 32], record: &[u8]) -> [u8; 32] {
        let mut data = Vec::with_capacity(TAG_LEN + record.len());
        data.extend_from_slice(previous);
        data.extend_from_slice(record);
        self.tag(DOMAIN_V1, &data)
    }
}

/// Key-store error (typed, redacted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStoreError {
    /// The private data directory could not be resolved.
    NoDataDir,
    /// I/O failed.
    Io(String),
    /// The existing key file is corrupt (wrong length) — never guessed.
    Corrupt,
    /// Atomic creation failed because a key already exists but could not be
    /// read as a valid key.
    Conflict,
}

impl std::fmt::Display for KeyStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDataDir => write!(f, "private data directory is unavailable"),
            Self::Io(message) => write!(f, "operation key store I/O failed: {message}"),
            Self::Corrupt => write!(f, "operation key file is corrupt"),
            Self::Conflict => write!(f, "operation key already exists but is unreadable"),
        }
    }
}

impl std::error::Error for KeyStoreError {}

/// The private key directory for one vault: `<vault>/.flavite/operations`
/// (OS-temp backing for virtual test vaults).
fn key_dir(vault_root: &Path, uuid: &uuid::Uuid) -> PathBuf {
    crate::identity::vault_private_backing_dir(vault_root, *uuid, "operations")
}

/// Load the vault operation key, creating it atomically (no-clobber) when
/// absent. The key lives inside the vault (`.flavite/operations/key.bin`),
/// so the vault is self-contained and portable. When two processes race to
/// create the same key (shared backing for virtual test vaults), the loser
/// reloads the winner's key instead of failing.
pub fn load_or_create_key_at_vault(
    vault_root: &Path,
    vault_uuid: &uuid::Uuid,
) -> Result<OperationKey, KeyStoreError> {
    let dir = key_dir(vault_root, vault_uuid);
    let path = dir.join(KEY_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let raw: [u8; 32] = bytes.try_into().map_err(|_| KeyStoreError::Corrupt)?;
            if is_degenerate(&OperationKey { raw }) {
                // An all-zero key can only be an artifact of the former
                // Windows stub RNG (never a real key). Regenerate it
                // atomically instead of trusting or propagating it: remove
                // the degenerate file, then fall through to create_new.
                // If a peer regenerates first, create_new's no-clobber
                // race path reloads the winner's valid key.
                match std::fs::remove_file(&path) {
                    Ok(()) => create_or_reload(&path),
                    Err(_) => match std::fs::read(&path) {
                        Ok(bytes) => bytes
                            .try_into()
                            .ok()
                            .filter(|raw: &[u8; 32]| !is_degenerate(&OperationKey { raw: *raw }))
                            .map(|raw| OperationKey { raw })
                            .ok_or(KeyStoreError::Conflict),
                        Err(error) => Err(KeyStoreError::Io(error.to_string())),
                    },
                }
            } else {
                Ok(OperationKey { raw })
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => create_or_reload(&path),
        Err(error) => Err(KeyStoreError::Io(error.to_string())),
    }
}

/// Create the key no-clobber; if a peer won the create race, reload the
/// winner's key when it is valid (right length, non-degenerate), else
/// report the conflict carrying the original I/O error.
fn create_or_reload(path: &Path) -> Result<OperationKey, KeyStoreError> {
    match create_new_key(path) {
        Ok(key) => Ok(key),
        Err(KeyStoreError::Io(message)) => std::fs::read(path)
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .filter(|raw| !raw.iter().all(|byte| *byte == 0))
            .map(|raw| OperationKey { raw })
            .ok_or(KeyStoreError::Conflict)
            .map_err(|_| KeyStoreError::Io(message)),
        Err(error) => Err(error),
    }
}

/// Atomically create a fresh key (no-clobber, fsynced). On Windows the
/// `create_new` flag + write is the atomicity bound we can offer; the file
/// is private (0600 where meaningful).
fn create_new_key(path: &Path) -> Result<OperationKey, KeyStoreError> {
    use std::io::Write;
    // Generate BEFORE creating the file: an RNG failure must never leave a
    // created-but-empty (corrupt) key file behind.
    let raw = rand_bytes()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| KeyStoreError::Io(e.to_string()))?;
    file.write_all(&raw)
        .map_err(|e| KeyStoreError::Io(e.to_string()))?;
    file.sync_all()
        .map_err(|e| KeyStoreError::Io(e.to_string()))?;
    drop(file);
    if let Some(parent) = path.parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .read(true)
                .mode(0o700)
                .open(parent);
        }
    }
    Ok(OperationKey { raw })
}

/// 256 random bits from the OS CSPRNG (`getrandom`: `/dev/urandom` /
/// `getrandom(2)` on Unix, BCryptGenRandom on Windows).
///
/// Failure is a typed `Io` error — never a panic, never zero bytes
/// (the former hand-rolled branches could silently produce zeros on
/// Windows; spec Slice 2, FR-11).
fn rand_bytes() -> Result<[u8; 32], KeyStoreError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| KeyStoreError::Io(error.to_string()))?;
    Ok(bytes)
}

/// Whether a key is degenerate (all zeros — never usable).
#[must_use]
pub const fn is_degenerate(key: &OperationKey) -> bool {
    let mut nonzero = false;
    let mut index = 0;
    while index < 32 {
        nonzero |= key.raw[index] != 0;
        index += 1;
    }
    !nonzero
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_created_atomically_and_roundtrips() {
        let vault_root =
            std::env::temp_dir().join(format!("flavite-opkey-test-{}", uuid::Uuid::now_v7()));
        let vault = uuid::Uuid::now_v7();
        let key = load_or_create_key_at_vault(&vault_root, &vault).expect("create");
        assert!(!is_degenerate(&key));
        let again = load_or_create_key_at_vault(&vault_root, &vault).expect("load");
        assert_eq!(key.raw, again.raw);
        let tag = key.tag(b"domain", b"payload");
        assert_eq!(tag, again.tag(b"domain", b"payload"));
        assert_ne!(tag, key.tag(b"other", b"payload"));
        let _ = std::fs::remove_dir_all(&vault_root);
    }

    #[test]
    fn corrupt_key_is_not_guessed() {
        let vault_root =
            std::env::temp_dir().join(format!("flavite-opkey-corrupt-{}", uuid::Uuid::now_v7()));
        let vault = uuid::Uuid::now_v7();
        let key_dir_path = key_dir(&vault_root, &vault);
        std::fs::create_dir_all(&key_dir_path).unwrap();
        std::fs::write(key_dir_path.join(KEY_FILE), b"short").unwrap();
        assert!(matches!(
            load_or_create_key_at_vault(&vault_root, &vault),
            Err(KeyStoreError::Corrupt)
        ));
        let _ = std::fs::remove_dir_all(&vault_root);
    }

    #[test]
    fn zero_key_on_disk_is_regenerated_never_trusted() {
        let vault_root =
            std::env::temp_dir().join(format!("flavite-opkey-zero-{}", uuid::Uuid::now_v7()));
        let vault = uuid::Uuid::now_v7();
        let key_dir_path = key_dir(&vault_root, &vault);
        std::fs::create_dir_all(&key_dir_path).unwrap();
        // Exactly what the former Windows stub RNG persisted.
        std::fs::write(key_dir_path.join(KEY_FILE), [0u8; 32]).unwrap();

        let key = load_or_create_key_at_vault(&vault_root, &vault).expect("regenerates");
        assert!(!is_degenerate(&key));
        let again = load_or_create_key_at_vault(&vault_root, &vault).expect("loads regenerated");
        assert_eq!(key.raw, again.raw, "regenerated key persists");
        let _ = std::fs::remove_dir_all(&vault_root);
    }

    #[test]
    fn record_tags_chain_previous_authenticator() {
        let key = OperationKey { raw: [7u8; 32] };
        let previous = [0u8; 32];
        let record = b"{\"seq\":1}";
        let tag = key.record_tag(&previous, record);
        let mut changed = record.to_vec();
        changed[3] = b'2';
        assert_ne!(tag, key.record_tag(&previous, &changed));
        assert_ne!(tag, key.record_tag(&[1u8; 32], record));
    }
}
