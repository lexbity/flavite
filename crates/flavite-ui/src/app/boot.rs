use super::*;

impl App {
    /// Open the configured vault and construct the shell.
    #[must_use]
    pub fn boot() -> Self {
        let root = crate::host::env::vault_root_from_env()
            .unwrap_or_else(crate::host::env::default_vault_root);
        Self::boot_from_root(root)
    }

    /// Construct the shell against an explicit vault root.
    ///
    /// When no vault can be opened, the shell starts vaultless on the start
    /// screen (FR-22): real open/create actions, never demo content.
    #[must_use]
    pub fn boot_from_root(root: PathBuf) -> Self {
        let mut app = Self::empty_at(root.clone());
        app.use_workbench_default = true;
        // Fixture-only knob: the visual harness stretches the autosave idle
        // window so a crash lands between the recovery checkpoint and the
        // autosave. Production execution never reads this variable.
        #[cfg(feature = "ui-test-support")]
        let config = {
            let mut config = VaultConfig::default();
            if let Ok(secs) = std::env::var("FLAVITE_HARNESS_AUTOSAVE_IDLE_SECS")
                && let Ok(idle) = secs.parse::<u64>()
            {
                config.autosave_idle_interval = std::time::Duration::from_secs(idle);
            }
            config
        };
        #[cfg(not(feature = "ui-test-support"))]
        let config = VaultConfig::default();
        match Flavite::open_root(root, config) {
            Ok(flavite) => {
                // Fixture-only knob: the workbench budget scenario shrinks
                // the retained-history budgets so truncation is reachable in
                // a real session. Production execution never reads this.
                #[cfg(feature = "ui-test-support")]
                if let Ok(bytes) = std::env::var("FLAVITE_HARNESS_HISTORY_BUDGET_BYTES")
                    && let Ok(bytes) = bytes.parse::<u64>()
                {
                    flavite.set_history_budgets_for_test(bytes, bytes, 500);
                }
                app.attach_vault(flavite)
            }
            Err(error) => {
                app.start.last_vault = flavite_api::read_last_vault_device().ok().flatten();
                app.start.error = Some(format!("Could not open that vault: {error}"));
                app.status = "Choose a vault folder to continue".into();
            }
        }
        app
    }

    /// Build the shell around an already-authorized facade. Fixture seam
    /// for integration tests.
    #[must_use]
    pub fn from_flavite(flavite: Flavite) -> Self {
        let root = flavite.vault_ref().root.clone();
        let mut app = Self::empty_at(root);
        app.attach_vault(flavite);
        app
    }

    pub(super) fn empty_at(root: PathBuf) -> Self {
        let mut ids = Ids::new();
        let workspace = WorkspaceState::with_ids(&mut ids);
        let adapter = Adapter::build(&workspace);
        let status = format!("Opening {}…", root.display());
        Self {
            flavite: None,
            root,
            adapter,
            notes: DocumentRegistry::default(),
            contexts: ContextRegistry::default(),
            reading: crate::host::reading::ReadingHost::default(),
            catalog_host: crate::host::catalog::CatalogHost::default(),
            note_search: crate::host::note_search::NoteSearchHost::default(),
            selection_search: crate::host::selection_search::SelectionSearchHost::default(),
            command_args: crate::host::command_args::CommandArgsHost::default(),
            diagnostics: crate::host::editor_diagnostics::DiagnosticsHost::default(),
            started_at: std::time::Instant::now(),
            replace: crate::host::replace::ReplaceHost::default(),
            replace_operations: crate::host::operations::OperationsHost::default(),
            encoding: crate::host::encoding::EncodingHost::default(),
            input_chains: BTreeMap::new(),
            linking: crate::host::linking::LinkIntents::default(),
            graph: {
                let mut host = crate::host::graph::GraphHost::default();
                host.backend = crate::host::graph::GraphBackend::from_env();
                host
            },
            search: crate::host::search::SearchHost::default(),
            history: crate::views::history::HistoryHost::default(),
            nav: crate::host::navigation::NavHost::default(),
            open_memory: crate::host::open_intents::OpenMemory::default(),
            tab_nav: crate::host::tab_nav::TabSelectionNav::default(),
            dialog: None,
            start: crate::host::dialogs::StartState::default(),
            notes_filters: BTreeMap::new(),
            search_focus_tried: BTreeSet::new(),
            link_verdict_requests: BTreeMap::new(),
            link_verdict_sequences: BTreeMap::new(),
            link_verdicts: BTreeMap::new(),
            persistence: crate::host::persistence::PersistenceHost::default(),
            appearance: crate::host::appearance::AppearanceHost::boot(),
            settings: crate::host::settings::SettingsHost::default(),
            closing: None,
            close_queue: Vec::new(),
            shutdown: None,
            named_layouts: Vec::new(),
            picker: Picker::default(),
            profile_picker: None,
            sidebar_filter: String::new(),
            file_browser: Default::default(),
            vault_search: Default::default(),
            sidebar_bounds: BTreeMap::new(),
            resizing_sidebar: false,
            sidebar_width_preview: None,
            menu_bar_visible: false,
            use_workbench_default: false,
            context_mode: crate::host::context_mode::ContextHost::default(),
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            strip_menu: None,
            gesture: gestures::TabGesture::default(),
            resize_preview: BTreeMap::new(),
            resizing_split: None,
            workspace_bounds: iced::Rectangle::new(
                iced::Point::ORIGIN,
                iced::Size::new(1180.0, 650.0),
            ),
            group_bounds: BTreeMap::new(),
            editor_bounds: BTreeMap::new(),
            menu_selected: 0,
            pointer: None,
            drag_revision: None,
            pointer_feedback: false,
            window_geometry_dirty: true,
            restore_pending: false,
            dialog_focus_pending: false,
            operations: OperationPump::default(),
            completion_backlog: VecDeque::new(),
            status,
            notices: VecDeque::new(),
            reconcile_progress: None,
            window_size: iced::Size::new(1180.0, 760.0),
            window_maximized: false,
            a11y_nodes: BTreeMap::new(),
            a11y_text_cache: std::cell::RefCell::default(),
            workspace,
        }
    }

    pub(super) fn attach_vault(&mut self, flavite: Flavite) {
        self.root = flavite.vault_ref().root.clone();
        // D-16: the composed catalog is checked once at attach; UI ids are
        // namespaced, so any overlap is a build defect worth surfacing.
        let core_ids: Vec<&str> = flavite.command_registry().command_ids().to_vec();
        let conflicts = host_commands::catalog_conflicts(&core_ids);
        if !conflicts.is_empty() {
            self.status = format!("Command catalog conflict: {}", conflicts.join(", "));
        }
        // Settings and preferences now load from the unified settings store (RFC-0007 S3)
        self.appearance.load(&flavite);
        self.record_keymap_adoption();
        // The Settings tab host loads its own resolved view (RFC-0007 S6).
        self.settings.load(&flavite);
        if let Some(note) = self.appearance.status_note() {
            self.status = format!("{} — {}", self.status, note);
        }
        // XPI themes: the selected package and the installed list load
        // once the facade exists; a broken package keeps the built-in
        // palettes and reports honestly.
        self.appearance.reload_theme_package(&flavite);
        self.appearance.reload_installed_themes(&flavite);
        if let Some(error) = &self.appearance.theme_error {
            self.status = format!("{} — {}", self.status, error);
        }
        self.flavite = Some(flavite);
        if conflicts.is_empty() && self.appearance.last_error.is_none() {
            self.status = "Vault ready".into();
        }
        // Graph pins load once through the API at attach (TD-11): a decode
        // or read failure is an honest report, never an overwrite.
        if let Some(flavite) = self.flavite.as_ref() {
            match flavite.read_graph_pins() {
                Ok(stored) => {
                    let observed = self.graph.pins.observe_read(stored);
                    if let Err(error) = observed {
                        self.status =
                            format!("{} — graph pins could not be read: {error}", self.status);
                    }
                }
                Err(error) => {
                    self.status = format!("Vault ready (graph pins unavailable: {error})");
                }
            }
        }
        // RFC-0004 W-D: the catalog arrives as a ticketed page, so the
        // saved-layout restore (which validates membership against the
        // catalog) defers to the first terminal acquisition outcome.
        self.restore_pending = true;
        self.request_catalog_refresh();
        // D-03: destination memory is session- and vault-local. A new vault
        // drops every remembered group/tab reference before the restore's
        // layout transactions repopulate it from acknowledged document focus.
        self.open_memory.reset();
        self.tab_nav.reset();
        crate::host::graph::sync_hosts(self);
        self.refresh_semantics();
        // Device-local launch memory (W10): best effort, never a gate for
        // vault usability.
        // Best effort: a missing data directory never blocks the vault.
        let _ = flavite_api::write_last_vault_device(&self.root);
    }

    /// Restore the vault-local workspace layout (RFC-0007 S4): decode, plan, and
    /// apply through one atomic reducer transaction; note tabs reopen
    /// through their normal open flights. Every failure is an honest
    /// report — never a default overwrite.
    pub(super) fn restore_workspace_layout(&mut self) {
        let Some(flavite) = &self.flavite else {
            return;
        };
        let stored = match flavite.read_workspace_layout() {
            Ok(Some(stored)) => {
                self.persistence.observe_generation(stored.generation);
                stored
            }
            Ok(None) => {
                if self.use_workbench_default {
                    self.use_writing_layout();
                }
                self.status = "Vault ready".into();
                return;
            }
            Err(error) => {
                self.status = format!("Workspace layout not restored: {error}");
                return;
            }
        };
        // stored.workspace is already the PersistedWorkspace, no need to decode
        let catalog: std::collections::BTreeSet<String> = self
            .catalog_host
            .entries
            .iter()
            .filter_map(|entry| entry.path.to_str().map(str::to_owned))
            .collect();
        let plan = match flavite_workspace::plan_restore(&stored.workspace, &catalog) {
            Ok(plan) => plan,
            Err(error) => {
                self.status = format!("Workspace layout not restored: {error:?}");
                return;
            }
        };
        let revision = self.workspace.revision();
        let action = LayoutAction::RestoreWorkspace {
            expected_revision: revision,
            tree: plan.tree.clone(),
            tabs: plan
                .tabs
                .iter()
                .map(|tab| (tab.id, tab.kind.clone()))
                .collect(),
            groups: stored
                .workspace
                .groups
                .iter()
                .filter_map(|group| {
                    let id = group.id.parse::<u128>().ok()?;
                    let members: Vec<TabId> = group
                        .tabs
                        .iter()
                        .filter_map(|tab| tab.parse::<u128>().ok().map(TabId::from_raw))
                        .collect();
                    let active = group.active.parse::<u128>().ok().map(TabId::from_raw)?;
                    Some((flavite_workspace::GroupId::from_raw(id), members, active))
                })
                .collect(),
            focus: plan.focus,
            maximized: plan.maximized,
            closed_history: plan.closed_history.clone(),
        };
        // The restore is the persisted truth, not a user-initiated split:
        // it bypasses the interactive fits gate and goes through the same
        // atomic reduce/validate/commit path.
        let outcome = flavite_workspace::reduce(&self.workspace, action);
        if let flavite_workspace::Outcome::Rejected(error) = &outcome {
            self.status = format!("Workspace layout not restored: {error}");
            return;
        }
        self.commit(outcome);
        let missing = plan
            .missing_notes
            .iter()
            .map(|locator| locator.components().join("/"))
            .collect::<Vec<_>>()
            .join(", ");
        let dropped = plan.report.len();
        let mut report = String::from("Workspace layout restored");
        if !missing.is_empty() {
            report.push_str(&format!("; missing notes: {missing}"));
        }
        if dropped > 0 {
            report.push_str(&format!("; {dropped} entries dropped"));
        }
        self.status = report;
    }

    /// Arrange the document area on the left and a graph on the right,
    /// retaining every tab and document buffer. Also used for a fresh vault.
    pub fn use_writing_layout(&mut self) {
        use flavite_workspace::{Arrangement, LayoutNode, Side, TabDropTarget, ViewKind};
        let Some(document_group) = self.navigation_group() else {
            return;
        };
        let has_document = self.workspace.group(&document_group).is_some_and(|group| {
            group.tabs().iter().any(|tab| {
                self.workspace
                    .tab(tab)
                    .is_some_and(|view| !matches!(view.kind(), ViewKind::Graph(_)))
            })
        });
        if !has_document {
            self.dispatch_layout(|expected_revision| LayoutAction::OpenEmpty {
                expected_revision,
                group: document_group,
            });
        }
        let existing = self
            .workspace
            .tabs()
            .find_map(|(tab, view)| matches!(view.kind(), ViewKind::Graph(_)).then_some(*tab));
        let graph = if let Some(tab) = existing {
            tab
        } else {
            self.dispatch_layout(|expected_revision| LayoutAction::OpenGraph {
                expected_revision,
                group: document_group,
            });
            self.workspace.focused_tab()
        };
        let on_right = self.workspace.group_of(graph).is_some_and(|graph_group| {
            matches!(self.workspace.tree(), LayoutNode::Split { arrangement: Arrangement::SideBySide, first, second, .. }
                if first.contains_group(document_group) && second.contains_group(graph_group))
        });
        if !on_right {
            self.dispatch_layout(|expected_revision| LayoutAction::MoveTab {
                expected_revision,
                tab: graph,
                target: TabDropTarget::SplitFrom {
                    group: document_group,
                    arrangement: Arrangement::SideBySide,
                    side: Side::Second,
                },
            });
        }
        self.dispatch_layout(|expected_revision| LayoutAction::ActivateTab {
            expected_revision,
            tab: graph,
        });
        self.dispatch_layout(|expected_revision| LayoutAction::FocusGroup {
            expected_revision,
            group: document_group,
        });
        self.set_sidebar_open(false);
    }

    /// Save the workspace layout immediately (W06: explicit flush with a
    /// durability acknowledgement in the status line). The flush always
    /// attempts the write: the debounce governs the autosave, never the
    /// acknowledgement, so "saved" is only reported after a durable receipt.
    pub fn save_layout_now(&mut self) {
        let request = self.persistence.flush_request();
        self.write_layout(request);
        match self.persistence.last_error() {
            None => {
                self.status = format!(
                    "Workspace layout saved (generation {})",
                    self.persistence.generation()
                )
            }
            Some(failure) => {
                self.status = format!("Workspace layout not saved: {failure:?}");
            }
        }
    }

    /// Reset the device-local layout: the next save stores the current
    /// default shell; notes are untouched (FR-17).
    pub fn reset_layout(&mut self) {
        self.named_layouts.clear();
        self.persistence
            .mark_dirty(Instant::now() - crate::host::persistence::LAYOUT_SAVE_DEBOUNCE);
        self.persist_workspace_layout();
        self.status = "Workspace layout reset; notes are untouched".into();
    }

    /// Persist the device-local workspace layout when the autosave is due
    /// (W06: debounce, receipts, retry; independent of note saves).
    pub(super) fn persist_workspace_layout(&mut self) {
        self.write_layout(self.persistence.due(Instant::now()));
    }

    /// Write the vault-local layout under this save request (RFC-0007 S4).
    /// Failures are recorded on the persistence host, never silent.
    pub(super) fn write_layout(&mut self, request: crate::host::persistence::SaveRequest) {
        let crate::host::persistence::SaveRequest::Write {
            expected_generation,
        } = request
        else {
            return;
        };
        let Some(flavite) = &self.flavite else {
            return;
        };
        let uuid = flavite.vault_ref().uuid.to_string();
        let persisted = flavite_workspace::persist_workspace(&self.workspace, &uuid);
        let named = self.named_layouts.clone();
        let persisted = flavite_workspace::PersistedWorkspace {
            named_layouts: named,
            ..persisted
        };
        // The store is behind &mut; go through the facade with a
        // fresh mutable borrow.
        let write = self
            .flavite
            .as_mut()
            .expect("checked above")
            .write_workspace_layout(expected_generation, &persisted);
        match write {
            Ok(generation) => self.persistence.record_success(generation),
            Err(flavite_api::FlaviteError::UserState(
                flavite_api::user_state::UserStateError::GenerationMismatch { expected, actual },
            )) => {
                self.persistence.record_failure(
                    crate::host::persistence::PersistenceFailure::GenerationMismatch {
                        expected,
                        actual,
                    },
                );
            }
            Err(flavite_api::FlaviteError::UserState(error)) => {
                self.persistence.record_failure(
                    crate::host::persistence::PersistenceFailure::Failed {
                        message: error.to_string(),
                    },
                );
            }
            Err(error) => {
                self.persistence.record_failure(
                    crate::host::persistence::PersistenceFailure::Failed {
                        message: error.to_string(),
                    },
                );
            }
        }
    }

    pub(crate) fn run_pending_restore(&mut self) {
        if !self.restore_pending {
            return;
        }
        self.restore_pending = false;
        self.restore_workspace_layout();
    }
}
