use super::*;

/// Build the per-vault attached services shared by every constructor.
///
/// RFC-0005 S5: `index_watch` is the watch half of the writer-side
/// generation broadcast when the vault was opened with
/// [`flavite_vault::Vault::open_with_generation_signal`] (the
/// [`Flavite::open_root`] production path). The graph service's wake loop
/// consumes it; a `None` watch falls back to control-channel + sweep wakes
/// (headless fixtures, CLI pools).
///
/// `vault_fs` lets hermetic fixtures back every vault-rooted store with an
/// in-memory filesystem and skip OS migrations against virtual roots.
pub(super) fn attach_services(
    uuid: uuid::Uuid,
    root: &std::path::Path,
    session: &Arc<Session>,
    index_watch: Option<Arc<flavite_index::GenerationWatch>>,
    data_dir: Option<&std::path::Path>,
    vault_fs: Option<flavite_fs::MemFs>,
) -> (
    flavite_vault::user_state::VaultUserStateStore,
    Arc<crate::graph_service::GraphService>,
    crate::settings_store::SettingsStore,
) {
    let (vault_user_state, settings_vault_store): (
        flavite_vault::user_state::VaultUserStateStore,
        Arc<flavite_vault::user_state::VaultUserStateStore>,
    ) = if let Some(fs) = vault_fs.clone() {
        (
            flavite_vault::user_state::VaultUserStateStore::new(Box::new(fs.clone()), root),
            Arc::new(flavite_vault::user_state::VaultUserStateStore::new(
                Box::new(fs),
                root,
            )),
        )
    } else {
        (
            flavite_vault::user_state::VaultUserStateStore::new(
                Box::new(flavite_fs::OsFs::new()),
                root,
            ),
            Arc::new(flavite_vault::user_state::VaultUserStateStore::new(
                Box::new(flavite_fs::OsFs::new()),
                root,
            )),
        )
    };
    let graph = crate::graph_service::GraphService::start_with_index_watch(
        crate::doctor::cache_db_path(root, uuid),
        Some(Arc::clone(session)),
        index_watch,
    );
    let settings_store =
        crate::settings_store::SettingsStore::new(settings_vault_store.clone(), true);
    // Initialize settings store with migration from legacy stores
    let vault_uuid = uuid.to_string();
    // Create a registry with built-in descriptors
    let registry = flavite_settings::registry::SettingRegistry::with_builtins();
    // Trigger migration if needed - this loads or creates the v2 settings document
    let _ = settings_store
        .load_or_migrate(&registry, root, data_dir, &vault_uuid)
        .map_err(|e| tracing::warn!("failed to load or migrate settings: {e}"));

    // OS-backed vaults migrate legacy device-local layout/theme state into
    // the vault root on disk. Hermetic fixtures own virtual roots and must
    // not touch the real filesystem.
    if vault_fs.is_none() {
        // Migrate workspace-layouts.json from device store to vault (RFC-0007 S4)
        if let Some(data_dir) = data_dir {
            let device_layout_path = data_dir
                .join("flavite")
                .join("workspace")
                .join(&vault_uuid)
                .join("workspace-layouts.json");
            let vault_layout_path = root.join(".flavite").join("workspace-layouts.json");

            // Only copy if vault version doesn't exist yet
            if device_layout_path.exists()
                && !vault_layout_path.exists()
                && std::fs::create_dir_all(vault_layout_path.parent().unwrap()).is_ok()
                && std::fs::read(&device_layout_path)
                    .is_ok_and(|bytes| std::fs::write(&vault_layout_path, &bytes).is_ok())
            {
                tracing::info!(
                    "migrated workspace layout from {} to {}",
                    device_layout_path.display(),
                    vault_layout_path.display()
                );
            }
        }

        // Migrate themes from device store to vault (RFC-0007 S5)
        if let Some(data_dir) = data_dir {
            let device_themes_root = data_dir.join("flavite").join("themes");
            let vault_themes_root = root.join(".flavite").join("themes");

            if device_themes_root.exists()
                && !vault_themes_root.exists()
                && let Ok(entries) = std::fs::read_dir(&device_themes_root)
                && std::fs::create_dir_all(&vault_themes_root).is_ok()
            {
                let mut copied = 0;
                for entry in entries.flatten() {
                    if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                        continue;
                    }
                    let theme_dir_name = entry.file_name();
                    let src_dir = device_themes_root.join(&theme_dir_name);
                    let dst_dir = vault_themes_root.join(&theme_dir_name);

                    // Skip if already exists in vault
                    if dst_dir.exists() {
                        continue;
                    }

                    // Copy theme files
                    for file_name in ["theme.flavite.xpi", "theme.json"] {
                        let src_file = src_dir.join(file_name);
                        let dst_file = dst_dir.join(file_name);
                        if src_file.exists()
                            && let Ok(bytes) = std::fs::read(&src_file)
                            && std::fs::create_dir_all(&dst_dir).is_ok()
                        {
                            let _ = std::fs::write(&dst_file, &bytes);
                        }
                    }
                    copied += 1;
                }
                if copied > 0 {
                    tracing::info!(
                        "migrated {copied} theme(s) from {} to {}",
                        device_themes_root.display(),
                        vault_themes_root.display()
                    );
                }
            }
        }
    }

    (vault_user_state, graph, settings_store)
}

impl Flavite {
    /// The one private constructor: attach the per-vault services, build
    /// the facade fields, and register the built-in commands. Every public
    /// constructor delegates here; only the identity source and the
    /// writer-side signal differ.
    pub(super) fn with_services(
        uuid: uuid::Uuid,
        root: PathBuf,
        session: Arc<Session>,
        index_watch: Option<Arc<flavite_index::GenerationWatch>>,
        data_dir: Option<&Path>,
    ) -> Result<Self, FlaviteError> {
        Self::with_services_inner(uuid, root, session, index_watch, data_dir, None)
    }

    pub(super) fn with_services_inner(
        uuid: uuid::Uuid,
        root: PathBuf,
        session: Arc<Session>,
        index_watch: Option<Arc<flavite_index::GenerationWatch>>,
        data_dir: Option<&Path>,
        vault_fs: Option<flavite_fs::MemFs>,
    ) -> Result<Self, FlaviteError> {
        let vault_ref = ApiVaultRef::new(uuid, root.clone());
        let vault_uuid = vault_ref.uuid.to_string();
        let generation_watch = index_watch.clone();
        let (vault_user_state, graph, settings_store) = attach_services(
            vault_ref.uuid,
            &root,
            &session,
            index_watch,
            data_dir,
            vault_fs.clone(),
        );
        let queries = crate::query_service::QueryService::new(
            Arc::clone(&session),
            uuid::Uuid::now_v7().as_u128(),
            Arc::clone(&graph),
        );
        let user_state = if let Some(dir) = data_dir {
            flavite_vault::user_state::UserStateStore::open_at(
                Box::new(flavite_fs::OsFs::new()),
                dir,
                &vault_uuid,
            )
            .ok()
        } else {
            flavite_vault::user_state::UserStateStore::open(
                Box::new(flavite_fs::OsFs::new()),
                &vault_uuid,
            )
            .ok()
        };
        let profiles = crate::profiles::ProfilesStore::at_vault(
            if let Some(fs) = vault_fs.clone() {
                Box::new(fs)
            } else {
                Box::new(flavite_fs::OsFs::new())
            },
            &root,
        );
        let themes = Some(if let Some(fs) = vault_fs {
            crate::themes::ThemeStore::at_vault(Box::new(fs), &root)
        } else {
            crate::themes::ThemeStore::at_vault(Box::new(flavite_fs::OsFs::new()), &root)
        });
        let flavite = Self {
            session,
            command_registry: CommandRegistry::new(),
            ingress: Mutex::new(()),
            operation_ids: Mutex::new(HashMap::new()),
            pending_requests: Mutex::new(HashSet::new()),
            terminal_backlog: Mutex::new(HashMap::new()),
            backlog_cv: Condvar::new(),
            notice_acks: Mutex::new(std::collections::BTreeMap::new()),
            next_notice_id: AtomicU64::new(1),
            catalog_sequence: AtomicU64::new(1),
            vault_ref,
            read_only: false,
            owned_vault: None,
            queries,
            user_state,
            themes,
            profiles,
            vault_user_state,
            graph,
            settings_store,
            // RFC-0005 S5: keep the writer-side watch (when the host opened
            // with a generation signal) for seams that recreate the service
            // (`set_graph_db_path_for_test` rewires the same one). Headless
            // constructors own no signal; their graph services wake on
            // control kicks and the sweep (RFC-0005 §5.3).
            generation_watch,
        };

        flavite.register_builtin_commands()?;

        Ok(flavite)
    }

    /// Test-only constructor for fixtures backed by an in-memory vault
    /// filesystem. Vault-rooted stores use `vault_fs` so virtual roots never
    /// touch the real filesystem during construction.
    #[doc(hidden)]
    pub fn open_for_test(
        identity: VaultIdentity,
        session: Session,
        _config: VaultConfig,
        data_dir: Option<&Path>,
        vault_fs: flavite_fs::MemFs,
    ) -> Result<Self, FlaviteError> {
        Self::with_services_inner(
            identity.uuid,
            identity.root,
            Arc::new(session),
            None,
            data_dir,
            Some(vault_fs),
        )
    }

    /// Open a vault and create a Flavite facade.
    ///
    /// # Arguments
    /// * `identity` - The vault identity
    /// * `session` - The headless Session
    /// * `config` - Vault configuration
    ///
    /// # Returns
    /// A new Flavite facade, or an error if the vault cannot be opened.
    pub fn open(
        identity: VaultIdentity,
        session: Session,
        _config: VaultConfig,
    ) -> Result<Self, FlaviteError> {
        Self::with_services(identity.uuid, identity.root, Arc::new(session), None, None)
    }

    /// Create a new Flavite with a custom session builder.
    ///
    /// This is useful for testing or when you need to customize the session.
    pub fn with_session(
        session: Session,
        vault_ref: ApiVaultRef,
        _config: VaultConfig,
    ) -> Result<Self, FlaviteError> {
        Self::with_services(
            vault_ref.uuid,
            vault_ref.root.clone(),
            Arc::new(session),
            None,
            None,
        )
    }

    /// Create a new Flavite with a shared Session reference.
    ///
    /// This is useful when the Session is owned by another component
    /// (e.g., the Vault in the CLI integration). The graph service starts
    /// without an index watch here: hosts that need the event spine use
    /// [`Flavite::open_root`], which wires the vault's generation broadcast
    /// into the service.
    pub fn with_vault(
        identity: VaultIdentity,
        session: Arc<Session>,
        config: VaultConfig,
    ) -> Result<Self, FlaviteError> {
        Self::with_vault_inner(identity, session, config, None, None)
    }

    pub(super) fn with_vault_inner(
        identity: VaultIdentity,
        session: Arc<Session>,
        _config: VaultConfig,
        index_watch: Option<Arc<flavite_index::GenerationWatch>>,
        data_dir: Option<&Path>,
    ) -> Result<Self, FlaviteError> {
        Self::with_services(identity.uuid, identity.root, session, index_watch, data_dir)
    }

    /// Open a vault and construct the public facade while retaining ownership
    /// guards for the lifetime of the facade.
    ///
    /// This is the production wiring for RFC-0005's event spine: the
    /// generation broadcast is constructed here (the only place owning both
    /// sides), the sender is handed into the vault's index actor — every
    /// committed structural generation publishes from the apply spine's
    /// commit sites (FR-1) — and the watch is held by the graph service's
    /// constructor seam.
    pub fn open_root(root: PathBuf, config: VaultConfig) -> Result<Self, FlaviteError> {
        Self::open_root_with_data_dir_and_signal(root, config, None)
    }

    /// Open a vault root with an explicit OS data directory (S8/M3); see
    /// [`Flavite::open_root`] and `flavite_vault::open::Vault::open_with_data_dir`.
    /// Freshness rides the graph service's sweep (no generation broadcast).
    pub fn open_root_with_data_dir(
        root: PathBuf,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
    ) -> Result<Self, FlaviteError> {
        Self::open_root_with_data_dir_and_signal(root, config, data_dir)
    }

    /// Open a vault root with an explicit OS data directory *and* the
    /// writer-side generation broadcast (RFC-0005 S1 + S8/M3 union). The
    /// broadcast is constructed here (the only place owning both sides):
    /// the sender is handed into the vault's index actor — every committed
    /// structural generation publishes from the apply spine's commit sites
    /// (FR-1) — and the watch is held by the graph service's constructor
    /// seam.
    pub fn open_root_with_data_dir_and_signal(
        root: PathBuf,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
    ) -> Result<Self, FlaviteError> {
        let (generation_signal, generation_watch) = flavite_index::GenerationSignal::new();
        let data_dir_clone = data_dir.clone();
        // RFC-0007 D-13: fold the vault document's resolved `[vault]`
        // settings into the caller-supplied config BEFORE the vault actor
        // is built (OnRestart fields take effect at open). A missing,
        // unreadable, or schema-newer document leaves the config untouched.
        let config = Self::vault_config_with_settings(&root, data_dir.as_deref(), config);
        let vault = Vault::open_with_data_dir_and_generation_signal(
            root,
            Box::new(flavite_fs::OsFs::new()),
            config.clone(),
            data_dir,
            generation_signal,
        )
        .map_err(|error| FlaviteError::VaultOpenError(error.to_string()))?;
        let mut flavite = Self::with_vault_inner(
            vault.identity().clone(),
            vault.session_arc(),
            config,
            Some(Arc::new(generation_watch)),
            data_dir_clone.as_deref(),
        )?;
        flavite.owned_vault = Some(vault);
        Ok(flavite)
    }

    /// RFC-0007 D-13: map the vault document's resolved `[vault]` settings
    /// onto a caller-supplied [`VaultConfig`] before the vault actor is
    /// built.
    ///
    /// Only the OnRestart vault settings are folded in (see
    /// [`crate::settings_store::apply_vault_settings`]). A missing document
    /// (fresh vault), an unreadable one, or a schema-newer document
    /// (read-only) leaves the config untouched — defaults equal
    /// `VaultConfig::default()` by construction, so the identity case is
    /// the common one.
    pub(super) fn vault_config_with_settings(
        root: &Path,
        data_dir: Option<&Path>,
        mut config: VaultConfig,
    ) -> VaultConfig {
        let _ = data_dir; // migration runs in attach_services after open (idempotent)
        let store = crate::settings_store::SettingsStore::new(
            Arc::new(flavite_vault::user_state::VaultUserStateStore::new(
                Box::new(flavite_fs::OsFs::new()),
                root,
            )),
            true,
        );
        let Ok(Some(stored)) = store.read() else {
            return config;
        };
        if stored.read_only {
            // Schema newer than this build: never interpret unknown shapes.
            return config;
        }
        let registry = flavite_settings::registry::SettingRegistry::with_builtins();
        let resolved = flavite_settings::resolve::RegistryResolve::resolve(&registry, &stored.doc);
        crate::settings_store::apply_vault_settings(&mut config, &resolved);
        config
    }
}
