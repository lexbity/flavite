//! Shared test support (RFC-0003 W01 `tests/support/`): one MemFs-backed
//! vault fixture builder and one Fs-delegating wrapper, used by every UI
//! integration test instead of per-file copies.

#![allow(dead_code)]

use flavite_fs::{DirEntry, Fs, MemFs, Metadata, Result};
use std::path::{Path, PathBuf};

/// `Fs` view over a shared `MemFs` (fixture plumbing for actor builders).
pub struct SharedFs(pub std::sync::Arc<MemFs>);

impl Fs for SharedFs {
    fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        self.0.canonicalize(path)
    }
    fn resolve_symlink(&self, path: &Path) -> Result<PathBuf> {
        self.0.resolve_symlink(path)
    }
    fn encode_path_key(&self, path: &Path) -> Result<Vec<u8>> {
        self.0.encode_path_key(path)
    }
    fn decode_path_key(&self, key: &[u8]) -> Result<PathBuf> {
        self.0.decode_path_key(key)
    }
    fn validate_in_root(&self, root: &Path, target: &Path) -> Result<()> {
        self.0.validate_in_root(root, target)
    }
    fn read_if_exists(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        self.0.read_if_exists(path)
    }
    fn read_capped(&self, path: &Path, max: u64) -> Result<Vec<u8>> {
        self.0.read_capped(path, max)
    }
    fn read_capped_in_root(&self, root: &Path, relative: &Path, max: u64) -> Result<Vec<u8>> {
        self.0.read_capped_in_root(root, relative, max)
    }
    fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.0.metadata(path)
    }
    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>> {
        self.0.read_dir(path)
    }
    fn exists(&self, path: &Path) -> Result<bool> {
        self.0.exists(path)
    }
    fn is_placeholder(&self, path: &Path) -> Result<bool> {
        self.0.is_placeholder(path)
    }
    fn write_new(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.0.write_new(path, bytes)
    }
    fn copy_mode(&self, from: &Path, to: &Path) -> Result<()> {
        self.0.copy_mode(from, to)
    }
    fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.0.create_dir_all(path)
    }
    fn remove(&self, path: &Path) -> Result<()> {
        self.0.remove(path)
    }
    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        self.0.remove_dir_all(path)
    }
    fn rename_replace(&self, from: &Path, to: &Path) -> Result<()> {
        self.0.rename_replace(from, to)
    }
    fn rename_no_replace(&self, from: &Path, to: &Path) -> Result<()> {
        self.0.rename_no_replace(from, to)
    }
    fn fsync_file(&self, path: &Path) -> Result<()> {
        self.0.fsync_file(path)
    }
    fn fsync_dir(&self, path: &Path) -> Result<()> {
        self.0.fsync_dir(path)
    }
    fn supports_retained_replace(&self) -> Result<bool> {
        self.0.supports_retained_replace()
    }
    fn exchange(&self, a: &Path, b: &Path) -> Result<()> {
        self.0.exchange(a, b)
    }
}

/// One note to seed into the fixture vault.
pub struct SeedNote<'a> {
    /// Vault-relative path components.
    pub components: &'a [&'a str],
    /// Note body.
    pub body: &'a str,
}

/// A fully assembled vault stack: real Session/index, MemFs contents, and
/// the attached UI [`App`].
pub struct UiFixture {
    pub app: flavite_ui::app::App,
    pub fs: std::sync::Arc<MemFs>,
    #[allow(dead_code)]
    pub cache: tempfile::TempDir,
}

/// Build the standard fixture: MemFs vault with `notes`, a SQLite index in
/// a tempdir, a real VaultActor/Session/facade, and the attached App with
/// device-local user state pointed at a disposable root.
///
/// # Panics
/// Panics on fixture plumbing failures (they are test defects, not
/// behaviors under test).
#[must_use]
pub fn ui_fixture(seed: u64, root: &str, notes: &[SeedNote]) -> UiFixture {
    let identity = flavite_api::VaultIdentity::new(uuid::Uuid::now_v7(), PathBuf::from(root), {
        let mut key = vec![seed as u8; 3];
        key[0] = (seed % 251) as u8;
        key
    });
    ui_fixture_with_identity(seed, identity, notes)
}

/// OS-unique root for MemFs fixtures.
///
/// Private recovery backing (`identity::vault_private_backing_dir`) uses the
/// real OS filesystem even for virtual MemFs vaults, so fixed roots leak
/// recovery journals between tests sharing a root and between the llvm-cov
/// and network-denied phases of `ci-extras-coverage`.
#[must_use]
pub fn unique_root(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("flavite-ui-{label}-{}", uuid::Uuid::new_v4()))
}

/// Build the fixture bound to a caller-chosen vault identity (restart
/// tests need the SAME identity so persisted vault keys match).
#[must_use]
pub fn ui_fixture_with_identity(
    seed: u64,
    identity: flavite_api::VaultIdentity,
    notes: &[SeedNote],
) -> UiFixture {
    let (flavite, fs, cache) = vault_stack(seed, identity, notes);
    UiFixture {
        app: flavite_ui::app::App::from_flavite(flavite),
        fs,
        cache,
    }
}

/// Build the vault stack WITHOUT attaching the UI app: tests that must seed
/// device-local state before attach (production ordering) use this.
///
/// # Panics
/// Panics on fixture plumbing failures.
#[must_use]
pub fn vault_stack(
    _seed: u64,
    identity: flavite_api::VaultIdentity,
    notes: &[SeedNote],
) -> (
    flavite_api::Flavite,
    std::sync::Arc<MemFs>,
    tempfile::TempDir,
) {
    use flavite_api::{Flavite, VaultConfig};
    use flavite_buffer::manager::BufferManager;
    use flavite_index::IndexActor;
    use flavite_vault::actor::VaultActorBuilder;
    use flavite_vault::channels::ChannelSet;
    use flavite_vault::session::Session;

    let fs = std::sync::Arc::new(MemFs::new());
    let root_path = identity.root.clone();
    fs.create_dir_all(&root_path).expect("vault root");
    for note in notes {
        let path = root_path.join(note.components.iter().collect::<PathBuf>());
        if let Some(parent) = path.parent() {
            fs.create_dir_all(parent).expect("note directory");
        }
        fs.write_new(&path, note.body.as_bytes()).expect("note");
    }
    let cache = tempfile::tempdir().expect("cache dir");
    let db = cache.path().join("fixture-index.sqlite3");
    drop(flavite_index::open_or_init(&db).expect("index"));
    let channels = ChannelSet::new();
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(SharedFs(fs.clone())) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).expect("index actor"))
        // Production wiring (flavite-vault/src/open.rs): the actor publishes
        // VaultChanged pulses into the channel the session drains. Without
        // this the UI never sees a reconcile that finishes after its first
        // catalog query — the catalog stays empty forever (stalled the
        // vault_search_workbench CI leg, 2026-11-21).
        .with_pulse_sender(channels.pulse.sender())
        .build()
        .expect("actor")
        .start()
        .expect("start");
    actor
        .wait_until_ready(std::time::Duration::from_secs(30))
        .expect("initial scan ready");
    let data_dir = cache.path().join("device");
    let session = Session::new_with_data_dir(
        identity.clone(),
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
        Some(data_dir.clone()),
    );
    let flavite = Flavite::open_for_test(
        identity,
        session,
        VaultConfig::default(),
        Some(&data_dir),
        (*fs).clone(),
    )
    .expect("facade");
    (flavite, fs, cache)
}

/// Build an additional facade over the SAME fixture filesystem: restart
/// persistence tests reopen the vault this way and observe the persisted
/// settings document through a fresh host. Returns the cache tempdir that
/// keeps the reopened index alive.
///
/// # Panics
/// Panics on fixture plumbing failures (test defects, not behaviors).
#[must_use]
pub fn reopen_facade(
    fs: &std::sync::Arc<MemFs>,
    root: &str,
) -> (flavite_api::Flavite, tempfile::TempDir) {
    use flavite_api::{Flavite, VaultConfig, VaultIdentity};
    use flavite_buffer::manager::BufferManager;
    use flavite_index::IndexActor;
    use flavite_vault::actor::VaultActorBuilder;
    use flavite_vault::channels::ChannelSet;
    use flavite_vault::session::Session;
    use std::path::PathBuf;

    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), PathBuf::from(root), vec![7]);
    let cache = tempfile::tempdir().expect("cache dir");
    let db = cache.path().join("reopen-index.sqlite3");
    drop(flavite_index::open_or_init(&db).expect("index"));
    let channels = ChannelSet::new();
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(SharedFs(fs.clone())) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).expect("index actor"))
        .with_pulse_sender(channels.pulse.sender())
        .build()
        .expect("actor")
        .start()
        .expect("start");
    actor
        .wait_until_ready(std::time::Duration::from_secs(30))
        .expect("initial scan ready");
    let session = Session::new(
        identity.clone(),
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    let mut flavite = Flavite::open(identity, session, VaultConfig::default()).expect("facade");
    flavite.set_vault_store_fs_for_test(fs.as_ref().clone());
    (flavite, cache)
}

/// Build a minimal valid `.xpi` theme package on disk for Settings-tab
/// theme tests (the same manifest shape flavite-api's theme fixtures use).
///
/// # Panics
/// Panics on fixture plumbing failures.
#[must_use]
pub fn fixture_theme_package(dir: &std::path::Path) -> std::path::PathBuf {
    use std::io::{Cursor, Write as _};
    let manifest = r##"{
        "manifest_version": 2,
        "name": "Settings Fixture",
        "browser_specific_settings": { "gecko": { "id": "settings@host" } },
        "theme": { "colors": { "frame": "#101010", "tab_background_text": "#eeeeee" } }
    }"##;
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("manifest.json", options).expect("entry");
        zip.write_all(manifest.as_bytes()).expect("bytes");
        zip.finish().expect("finish");
    }
    let path = dir.join("settings-fixture.xpi");
    std::fs::write(&path, buffer.into_inner()).expect("package file");
    path
}

/// Reconcile a pre-attach vault stack, waiting for the async completion.
///
/// # Panics
/// Panics if the reconcile is rejected or times out (fixture plumbing).
pub fn reconcile(flavite: &flavite_api::Flavite) {
    use flavite_api::{ExecutionResult, Invocation, Origin};
    use std::time::{Duration, Instant};
    let result = flavite.execute(Invocation::new(
        flavite.command_registry().next_request_id(),
        "vault.reconcile",
        serde_json::json!({ "scope": "full", "mode": "fast" }),
        Origin::Gui,
    ));
    let ExecutionResult::Pending { request_id } = result else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        flavite.pump();
        let done = flavite.wait_for_operation(request_id);
        if !matches!(done, ExecutionResult::Pending { .. }) {
            assert!(done.is_success(), "reconcile: {done:?}");
            return;
        }
        assert!(Instant::now() < deadline, "reconcile never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}
