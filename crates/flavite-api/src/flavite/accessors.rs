use super::*;

impl Flavite {
    /// Get the vault reference.
    #[must_use]
    pub fn vault_ref(&self) -> &ApiVaultRef {
        &self.vault_ref
    }

    /// Test/harness configuration: override the app-wide and per-buffer
    /// retained-history budgets (FEUX-0002 X01). Production execution never
    /// reads environment knobs; only the test-support boot path calls this.
    pub fn set_history_budgets_for_test(
        &self,
        app_bytes: u64,
        buffer_bytes: u64,
        buffer_nodes: u64,
    ) {
        self.session.set_app_history_budget(app_bytes);
        self.session
            .set_buffer_history_budgets(buffer_bytes, buffer_nodes);
    }

    /// Get the command registry.
    #[must_use]
    pub fn command_registry(&self) -> &CommandRegistry {
        &self.command_registry
    }

    /// Check if the vault is read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Set the vault to read-only mode.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Advance accepted Session work and publish terminal completions. Hosts
    /// call this regularly; notice acknowledgement never gates this pump.
    pub fn pump(&self) {
        self.session.pump();
    }

    /// Whether a canonical note path currently has a shared Session buffer.
    #[must_use]
    pub fn is_note_open(&self, path: &std::path::Path) -> bool {
        self.session.is_open(path)
    }

    /// Poll typed events with notice credits. Pulses are lossy hints and do
    /// not consume credits. At most `min(credits, available capacity)` notices
    /// are removed from the Session; outstanding notices are never evicted or
    /// auto-acknowledged when the host stops presenting them.
    pub fn poll_events(&self, notice_credits: usize) -> Vec<EventDelivery> {
        use flavite_vault::channels::{Notice, Pulse};

        let available = MAX_NOTICE_ACKS.saturating_sub(self.notice_acks.lock_recovering().len());
        let notice_limit = notice_credits.min(available);
        let mut events = Vec::new();
        for event in self.session.drain_events() {
            if let Some(event) = Self::session_event_to_api(&self.vault_ref, event) {
                events.push(EventDelivery {
                    notice_id: None,
                    event,
                });
            }
        }
        for pulse in self.session.drain_pulses() {
            let event = match pulse {
                Pulse::VaultChanged {
                    epoch,
                    generation,
                    summary,
                } => crate::Event::VaultChanged {
                    vault: self.vault_ref.clone(),
                    epoch: epoch.value(),
                    generation: generation.value(),
                    added: summary.added,
                    changed: summary.changed,
                    removed: summary.removed,
                },
                Pulse::ReconcileProgress { done, total } => {
                    crate::Event::ReconcileProgress { done, total }
                }
                Pulse::Invalidate { note } => crate::Event::Invalidate {
                    vault: self.vault_ref.clone(),
                    note_path: note.path.to_string_lossy().into_owned(),
                },
            };
            events.push(EventDelivery {
                notice_id: None,
                event,
            });
        }
        for notice in self.session.drain_notices_limit(notice_limit) {
            let event = match &notice {
                Notice::RenameSuggested {
                    from,
                    to,
                    tier,
                    inbound,
                } => crate::Event::RenameSuggested {
                    vault: self.vault_ref.clone(),
                    from: from.clone(),
                    to: to.clone(),
                    tier: tier.as_str().into(),
                    inbound: *inbound,
                },
                Notice::Conflict { note } => crate::Event::Conflict {
                    vault: self.vault_ref.clone(),
                    note_path: note.path.to_string_lossy().into_owned(),
                },
                Notice::RecoveryOffer { note } => crate::Event::RecoveryOffer {
                    vault: self.vault_ref.clone(),
                    note_path: note.path.to_string_lossy().into_owned(),
                },
                Notice::ActionRequired { code, note } => crate::Event::ActionRequired {
                    vault: self.vault_ref.clone(),
                    code: (*code).into(),
                    note_path: note.as_ref().map(|n| n.path.to_string_lossy().into_owned()),
                },
                Notice::LinksBroken { from, count } => crate::Event::LinksBroken {
                    vault: self.vault_ref.clone(),
                    from: from.clone(),
                    count: *count,
                },
            };
            let id = NoticeId(self.next_notice_id.fetch_add(1, Ordering::Relaxed));
            self.notice_acks
                .lock_recovering()
                .insert(id, (event.clone(), notice));
            events.push(EventDelivery {
                notice_id: Some(id),
                event,
            });
        }
        events
    }

    /// Map a vault `SessionEvent` onto the api-tier event surface. Variants
    /// the vault already delivers through dedicated channels (pulses /
    /// notices) are filtered here; `Panicked` MUST surface so UI/CLI hosts
    /// observe contained session panics without importing vault types
    /// (FR-8). Pure function of `(vault_ref, event)` — testable directly.
    pub(super) fn session_event_to_api(
        vault: &ApiVaultRef,
        event: flavite_vault::session::SessionEvent,
    ) -> Option<crate::Event> {
        use flavite_vault::session::SessionEvent;
        match event {
            SessionEvent::ExternalChangeDetected { path, deleted } => {
                Some(crate::Event::ExternalChangeDetected {
                    vault: vault.clone(),
                    note_path: path.to_string_lossy().into_owned(),
                    deleted,
                })
            }
            SessionEvent::Panicked {
                message,
                panics_total,
            } => Some(crate::Event::SessionPanicked {
                vault: vault.clone(),
                message,
                panics_total,
            }),
            _ => None,
        }
    }

    /// Acknowledge a notice only after its host presentation is visible.
    /// This never completes a command or advances journal work.
    pub fn acknowledge_notice(&self, id: NoticeId) -> bool {
        let mut pending = self.notice_acks.lock_recovering();
        if let Some((_, notice)) = pending.remove(&id) {
            self.session.acknowledge_notice(&notice);
            return true;
        }
        false
    }

    /// Inject a typed notice as if the core had raised it. Test-only seam
    /// for host-boundary notice-ledger conformance; not part of the API.
    #[doc(hidden)]
    pub fn inject_notice_for_test(&self, code: &'static str) {
        self.session
            .notice_channel()
            .send(flavite_vault::channels::Notice::ActionRequired { code, note: None });
    }

    /// The bounded asynchronous context query service (W04).
    #[must_use]
    pub const fn query_service(&self) -> &crate::query_service::QueryService {
        &self.queries
    }

    /// The vault's theme store (`.flavite/themes/`), always present for an
    /// opened vault. Hosts read installed packages for rendering; mutations
    /// go through the `theme.*` commands so the capability gate applies.
    #[must_use]
    pub fn themes(&self) -> Option<&crate::themes::ThemeStore> {
        self.themes.as_ref()
    }

    /// The vault's profiles store (`.flavite/profiles/`), always present for
    /// an opened vault (FEUX-0003 X06). Profiles are inert TOML documents
    /// that capture the delta from descriptor defaults for visible settings.
    /// They are NOT live-linked; explicit apply through the settings funnel
    /// is required.
    #[must_use]
    pub fn profiles(&self) -> &crate::profiles::ProfilesStore {
        &self.profiles
    }

    /// Current number of notice credits held by the host.
    #[must_use]
    pub fn outstanding_notice_count(&self) -> usize {
        self.notice_acks.lock_recovering().len()
    }

    /// Ask the vault actor to perform its throttled focus verification.
    pub fn focus(&self) -> Result<(), FlaviteError> {
        self.session.focus().map_err(FlaviteError::SessionOperation)
    }

    /// Cumulative drift observations from the vault actor.
    #[must_use]
    pub fn drift_found_total(&self) -> u64 {
        self.session.drift_found_total()
    }

    /// Resolve an editor link using the vault index's canonical resolver.
    pub fn resolve_target(
        &self,
        target_key: impl Into<String>,
        raw_target: impl Into<String>,
        is_embed: bool,
        source_path_key: Option<String>,
    ) -> Result<flavite_index::resolver::Resolution, FlaviteError> {
        self.session
            .resolve_target(
                target_key.into(),
                raw_target.into(),
                is_embed,
                source_path_key,
            )
            .map_err(FlaviteError::IndexError)
    }

    /// Resolve a note-link spelling through the canonical index resolver.
    /// The facade computes the resolver key so GUI callers never duplicate
    /// syntax normalization policy.
    pub fn resolve_note_target(
        &self,
        raw_target: impl Into<String>,
        source_path_key: Option<String>,
    ) -> Result<flavite_index::resolver::Resolution, FlaviteError> {
        let raw_target = raw_target.into();
        self.resolve_target(
            flavite_syntax::text::fold_key(&raw_target),
            raw_target,
            false,
            source_path_key,
        )
    }

    /// Decode a resolved entity's native path bytes into the vault-relative
    /// path it selects. Pure decode through the vault filesystem identity
    /// codec: no filesystem or database access on the calling thread.
    pub fn decode_note_path(
        &self,
        path_native: Vec<u8>,
    ) -> Result<std::path::PathBuf, FlaviteError> {
        self.session
            .decode_graph_paths(vec![path_native])
            .map_err(FlaviteError::IndexError)?
            .pop()
            .ok_or_else(|| FlaviteError::IndexError("native path decode produced no path".into()))
    }

    /// Read the settings document from the vault store (RFC-0007 S2).
    ///
    /// Returns `None` if no settings document exists. Use `settings_read` for
    /// a resolved view with defaults.
    pub fn read_stored_settings(
        &self,
    ) -> Result<Option<crate::settings_store::StoredSettings>, FlaviteError> {
        self.settings_store.read().map_err(FlaviteError::from)
    }

    /// Read and resolve the settings document against the registry.
    ///
    /// This is the typed entry point for settings consumption: it returns
    /// all effective values (document values with defaults filled in).
    pub fn settings_read(&self) -> Result<crate::settings_store::ResolvedSettings, FlaviteError> {
        use flavite_settings::resolve::RegistryResolve;
        let registry = flavite_settings::registry::SettingRegistry::with_builtins();
        let stored = self
            .settings_store
            .load_or_initialize(&registry)
            .map_err(FlaviteError::from)?;
        let resolved = registry.resolve(&stored.doc);
        Ok(crate::settings_store::ResolvedSettings {
            resolved,
            generation: stored.generation,
            read_only: stored.is_read_only(),
            warnings: stored.warnings,
        })
    }

    /// Write the settings document to the vault store with CAS (RFC-0007 S2).
    ///
    /// This is the typed entry point for settings mutation. It validates the
    /// document against the registry and enforces the 256 KiB bound.
    pub fn settings_write(
        &self,
        doc: &flavite_settings::document::SettingsDoc,
        expected_generation: u64,
    ) -> Result<u64, FlaviteError> {
        self.settings_store
            .write(doc, expected_generation)
            .map_err(FlaviteError::from)
    }

    /// Set a single setting value by ID (RFC-0007 S2).
    ///
    /// This is a convenience method that reads the current document, sets the
    /// value, validates it, and writes with CAS.
    pub fn settings_set(
        &self,
        id: &str,
        value: flavite_settings::value::SettingValue,
    ) -> Result<u64, FlaviteError> {
        let registry = flavite_settings::registry::SettingRegistry::with_builtins();
        // Validate ID is not reserved
        if flavite_settings::registry::SettingRegistry::is_reserved_namespace(id) {
            return Err(FlaviteError::Settings(
                crate::settings_store::SettingsStoreError::Codec(
                    flavite_settings::error::SettingsCodecError::ReservedNamespace(id.to_owned()),
                ),
            ));
        }
        // Set and persist
        self.settings_store
            .set_value(&registry, id, value)
            .map_err(FlaviteError::from)
    }

    /// The last-good settings backup, when one exists (RFC-0007 FR-10: the
    /// diagnosis path behind the unparseable-document restore affordance).
    pub fn settings_backup(
        &self,
    ) -> Result<Option<crate::settings_store::StoredSettings>, FlaviteError> {
        self.settings_store.backup().map_err(FlaviteError::from)
    }

    /// Restore the last-good settings backup over the (unparseable)
    /// document under the current generation (RFC-0007 FR-10). Returns the
    /// new generation.
    pub fn settings_restore_backup(&self) -> Result<u64, FlaviteError> {
        self.settings_store
            .restore_backup()
            .map_err(FlaviteError::from)
    }

    /// Get the setting descriptors from the registry.
    ///
    /// Returns the complete built-in descriptor table (RFC-0007 D-04).
    pub fn setting_descriptors(&self) -> Vec<flavite_settings::descriptor::SettingDescriptor> {
        flavite_settings::registry::SettingRegistry::builtins()
    }

    // ============ FEUX-0003 X06: Profile operations ============

    /// List all stored profiles (FEUX-0003 X06).
    ///
    /// Returns a list of all profile identities sorted by name.
    pub fn profiles_list(&self) -> Result<Vec<crate::profiles::StoredProfile>, FlaviteError> {
        self.profiles
            .list()
            .map_err(|e| FlaviteError::ProfilesError(e.to_string()))
    }

    /// Create a profile from the current resolved settings (FEUX-0003 X06).
    ///
    /// Captures the delta from descriptor defaults for visible descriptors only.
    /// The profile is stored inertly; apply must be called separately.
    ///
    /// # Arguments
    /// * `name` - The display name for the profile (sanitized and hashed for the id).
    ///
    /// # Returns
    /// The stored profile on success.
    pub fn profiles_create_from_current(
        &self,
        name: &str,
    ) -> Result<crate::profiles::StoredProfile, FlaviteError> {
        use flavite_settings::codec::serialize;

        // Get the current resolved settings
        let resolved_settings = self.settings_read()?;
        let registry = flavite_settings::registry::SettingRegistry::with_builtins();

        // Capture the delta using the resolved field
        let delta_doc =
            flavite_settings::resolve::capture_delta(&resolved_settings.resolved, &registry);

        // Serialize to TOML
        let toml_string =
            serialize(&delta_doc).map_err(|e| FlaviteError::ProfilesParseError(e.to_string()))?;
        let toml_bytes = toml_string.into_bytes();

        // Create the profile in the store
        self.profiles
            .create(name, &toml_bytes)
            .map_err(|e| FlaviteError::ProfilesError(e.to_string()))
    }

    /// Read a profile's raw bytes by id (FEUX-0003 X06).
    pub fn profiles_read_bytes(&self, id: &str) -> Result<Vec<u8>, FlaviteError> {
        self.profiles
            .read_bytes(id)
            .map_err(|e| FlaviteError::ProfilesError(e.to_string()))
    }

    /// Delete a profile by id (FEUX-0003 X06).
    ///
    /// # Arguments
    /// * `id` - The internal profile id (not the display name).
    pub fn profiles_delete(&self, id: &str) -> Result<(), FlaviteError> {
        self.profiles
            .delete(id)
            .map_err(|e| FlaviteError::ProfilesError(e.to_string()))
    }

    /// Export a profile to a host path (FEUX-0003 X06).
    ///
    /// Copies the profile's TOML bytes to the specified path.
    ///
    /// # Arguments
    /// * `id` - The internal profile id.
    /// * `path` - The destination path on the host filesystem.
    pub fn profiles_export_path(
        &self,
        id: &str,
        path: &std::path::Path,
    ) -> Result<(), FlaviteError> {
        // Use the host OS filesystem for export, rooted at the same
        // `<vault>/.flavite/profiles` store the vault uses.
        let os_fs = Box::new(flavite_fs::OsFs::new());
        let store_with_os = crate::profiles::ProfilesStore::at_vault(os_fs, &self.vault_ref().root);
        store_with_os
            .export_path(id, path)
            .map_err(|e| FlaviteError::ProfilesError(e.to_string()))
    }

    /// Import a profile from a host path (FEUX-0003 X06).
    ///
    /// Reads the TOML file from the host filesystem and creates a new profile
    /// in the vault's store.
    /// The profile name is derived from the file stem.
    ///
    /// # Arguments
    /// * `path` - The source path on the host filesystem.
    ///
    /// # Returns
    /// The stored profile on success.
    pub fn profiles_import_path(
        &self,
        path: &std::path::Path,
    ) -> Result<crate::profiles::StoredProfile, FlaviteError> {
        // Use the host OS filesystem for import, rooted at the same
        // `<vault>/.flavite/profiles` store the vault uses.
        let os_fs = Box::new(flavite_fs::OsFs::new());
        let store_with_os = crate::profiles::ProfilesStore::at_vault(os_fs, &self.vault_ref().root);
        store_with_os
            .import_path(path)
            .map_err(|e| FlaviteError::ProfilesError(e.to_string()))
    }

    /// Apply a profile to the current settings (FEUX-0003 X06/E-13).
    ///
    /// This is a ONE atomic CAS write through the settings funnel:
    /// 1. Read the profile document
    /// 2. Parse with the codec (schema > 2 -> refuse)
    /// 3. Merge: clone current doc, set each applicable key (known-visible only;
    ///    invalid values substituted with warnings; unknown/hidden skipped with warnings)
    /// 4. Write once via settings_write CAS
    /// 5. On success: re-resolve, live-apply, report counts + pending restart
    ///
    /// Apply is NOT undoable step-wise and has NO confirmation dialog.
    /// Recovery is the always-visible "Restore last settings backup" affordance.
    ///
    /// # Arguments
    /// * `id` - The internal profile id.
    ///
    /// # Returns
    /// A result with counts of changed settings and restart-pending settings.
    pub fn profiles_apply(&self, id: &str) -> Result<ApplyProfileResult, FlaviteError> {
        use flavite_settings::codec::parse;

        // Step 1: Read the profile bytes
        let profile_bytes = self.profiles_read_bytes(id)?;

        // Step 2: Parse the profile document
        let profile_text = String::from_utf8(profile_bytes)
            .map_err(|e| FlaviteError::ProfilesParseError(e.to_string()))?;
        let parsed = parse(Some(&profile_text))
            .map_err(|e| FlaviteError::ProfilesParseError(e.to_string()))?;

        // Check schema version (must be <= 2)
        if parsed.doc.schema > 2 {
            return Err(FlaviteError::ProfilesSchemaNewer);
        }

        // Step 3: Get current document and generation
        let stored_settings = self
            .settings_store
            .read()?
            .ok_or(FlaviteError::ProfilesError(
                "No settings document found".to_string(),
            ))?;
        let current_doc = stored_settings.doc;
        let current_generation = stored_settings.generation;
        let registry = flavite_settings::registry::SettingRegistry::with_builtins();

        // Step 4: Merge: clone current, apply profile overrides
        let mut merged_doc = current_doc.clone();
        let mut changed_count = 0;
        let mut warnings = Vec::new();
        let mut restart_pending = 0;
        let profile_doc = &parsed.doc;

        // Apply each section/key from the profile
        for (section, section_map) in &profile_doc.sections {
            for (key, value) in section_map {
                let full_key = format!("{}.{}", section, key);

                // Check if this is a known descriptor
                if let Some(descriptor) = registry.lookup(&full_key) {
                    // Check visibility (E-12: hidden keys are never applied)
                    if descriptor.visibility == flavite_settings::descriptor::Visibility::Hidden {
                        warnings.push(format!("Skipping hidden key: {full_key}"));
                        continue;
                    }

                    // Validate the value against the descriptor
                    if let Err(validate_err) = descriptor.validate_value(value) {
                        warnings.push(format!("Invalid value for {full_key}: {validate_err}"));
                        // Substitute with descriptor default
                        let default_value = descriptor.kind.default_value();
                        let _ = merged_doc.set(&full_key, default_value, &registry);
                        continue;
                    }

                    // Set the value
                    let _ = merged_doc.set(&full_key, value.clone(), &registry);
                    changed_count += 1;

                    // Check if this requires restart
                    if descriptor.apply == flavite_settings::descriptor::Apply::OnRestart {
                        restart_pending += 1;
                    }
                } else {
                    // Unknown key: preserve in stored file but skip on apply with warning
                    warnings.push(format!("Unknown key: {full_key}"));
                }
            }
        }

        // Step 5: Write via CAS (using the generation we already retrieved)
        self.settings_write(&merged_doc, current_generation)
            .map_err(|e| FlaviteError::SettingsWriteError(e.to_string()))?;

        // Re-resolve settings to apply changes
        let _ = self.settings_read()?;

        Ok(ApplyProfileResult {
            changed: changed_count,
            restart_pending,
            warnings,
        })
    }

    /// Test-only seam: rewire every vault-rooted store (vault user state,
    /// theme packages, settings) onto a caller-owned `MemFs` so vault
    /// persistence is exercised hermetically — fixtures root vaults at
    /// virtual paths no real filesystem can address. The settings document
    /// is (re-)initialized on the new filesystem. Never part of the
    /// production path.
    #[doc(hidden)]
    pub fn set_vault_store_fs_for_test(&mut self, fs: flavite_fs::MemFs) {
        let root = self.vault_ref().root.clone();
        self.vault_user_state =
            flavite_vault::user_state::VaultUserStateStore::new(Box::new(fs.clone()), &root);
        self.themes = Some(crate::themes::ThemeStore::at_vault(
            Box::new(fs.clone()),
            &root,
        ));
        self.profiles = crate::profiles::ProfilesStore::at_vault(Box::new(fs.clone()), &root);
        let settings_vault_store = Arc::new(flavite_vault::user_state::VaultUserStateStore::new(
            Box::new(fs.clone()),
            &root,
        ));
        self.settings_store = crate::settings_store::SettingsStore::new(settings_vault_store, true);
        let registry = flavite_settings::registry::SettingRegistry::with_builtins();
        let _ = self.settings_store.load_or_migrate(
            &registry,
            &root,
            None,
            &self.vault_ref().uuid.to_string(),
        );
    }
}
