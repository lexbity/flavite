use super::*;

impl App {
    /// Exact resolver decorations matching the editor's buffer revision.
    #[must_use]
    pub fn editor_link_resolutions(
        &self,
        tab: TabId,
        incarnation: u64,
        buffer_id: u64,
        revision: u64,
    ) -> std::sync::Arc<std::collections::HashMap<String, flavite_editor::LinkResolution>> {
        self.link_verdicts
            .get(&tab)
            .filter(|snapshot| {
                snapshot.incarnation == incarnation
                    && snapshot.buffer_id == buffer_id
                    && snapshot.revision == revision
            })
            .map_or_else(
                || std::sync::Arc::new(std::collections::HashMap::new()),
                |snapshot| snapshot.values.clone(),
            )
    }

    /// The Notes view filter text for one tab.
    #[must_use]
    pub fn notes_filter(&self, tab: TabId) -> &str {
        self.notes_filters
            .get(&tab)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// The focused note tab, when the focused view is a note.
    #[must_use]
    pub fn focused_note_tab(&self) -> Option<TabId> {
        let tab = self.workspace.focused_tab();
        matches!(
            self.workspace
                .tab(&tab)
                .map(flavite_workspace::ViewSession::kind),
            Some(flavite_workspace::ViewKind::Note(_))
        )
        .then_some(tab)
    }

    /// Request focus for a just-opened Search view's input, once per tab.
    /// The pane mounts one frame after the open commit, so the focus issued
    /// at dispatch time lands before the widget exists; the pump retries.
    pub(super) fn focus_fresh_search_input(&mut self) -> Option<iced::Task<Message>> {
        let tab = self.focused_group().and_then(|group| {
            self.workspace
                .group(&group)
                .map(|g| g.active())
                .filter(|active| {
                    matches!(
                        self.workspace
                            .tab(active)
                            .map(flavite_workspace::ViewSession::kind),
                        Some(flavite_workspace::ViewKind::Search)
                    )
                })
        })?;
        if self.search_focus_tried.contains(&tab) || self.search.tabs.contains_key(&tab) {
            return None;
        }
        self.search_focus_tried.insert(tab);
        let id = iced::widget::Id::from(format!(
            "{}{}",
            crate::views::search::SEARCH_INPUT_ID_PREFIX,
            tab.raw()
        ));
        Some(iced::widget::operation::focus(id))
    }

    /// The locator of one note tab.
    #[must_use]
    pub fn note_locator(&self, tab: TabId) -> Option<NoteLocator> {
        match self
            .workspace
            .tab(&tab)
            .map(flavite_workspace::ViewSession::kind)
        {
            Some(flavite_workspace::ViewKind::Note(note)) => Some(note.locator().clone()),
            _ => None,
        }
    }

    /// Whether a history restore is currently possible for this note: the
    /// note must be open with a live buffer (restore never opens notes).
    #[must_use]
    pub fn can_restore_history(&self, locator: &NoteLocator) -> bool {
        let Some(flavite) = &self.flavite else {
            return false;
        };
        flavite.is_note_open(&locator.to_path(&self.root))
    }

    /// Menu-initiated selection/caret command (W10 Selection menu): resolve
    /// `usize::MAX` against the live buffer and route through the same
    /// acknowledged interaction path as native selection actions.
    pub(super) fn selection_command(&mut self, tab: TabId, anchor: usize, head: usize) {
        let Some(view) = self.note_editor_view(tab) else {
            return;
        };
        let incarnation = self.notes.incarnation(tab).unwrap_or(0);
        let resolve = |at: usize| {
            if at == usize::MAX {
                view.text.len()
            } else {
                at
            }
        };
        self.accessible_selection(
            tab,
            incarnation,
            view.revision,
            resolve(anchor),
            resolve(head),
        );
    }

    /// One step of the group's tab-selection history (W10): activate the
    /// previous (or next) selected tab. The selection host already moved
    /// its `current`, so the committed activation observes as a no-op and
    /// never re-records.
    pub(super) fn tab_navigate(&mut self, group: GroupId, forward: bool) -> Task<Message> {
        let live = |tab: TabId| self.workspace.tab(&tab).is_some();
        let target = if forward {
            self.tab_nav.go_forward(group, live)
        } else {
            self.tab_nav.go_back(group, live)
        };
        let Some(target) = target else {
            return Task::none();
        };
        let committed = self.dispatch_layout_result(|revision| LayoutAction::ActivateTab {
            expected_revision: revision,
            tab: target,
        });
        if committed {
            self.status = if forward { "Forward" } else { "Back" }.into();
        } else {
            // The activation refused (composition guard): undo the
            // selection move so the stacks stay truthful.
            self.tab_nav.undo_step(group, target, forward);
        }
        Task::none()
    }

    /// One step of per-view back/forward navigation (W10). The replacement
    /// is a typed reducer transaction; the nav host records the move only
    /// when the transaction committed.
    pub(super) fn navigate_history(&mut self, tab: TabId, forward: bool) {
        if !matches!(
            self.workspace
                .tab(&tab)
                .map(flavite_workspace::ViewSession::kind),
            Some(flavite_workspace::ViewKind::Note(_))
        ) {
            self.status = "Back/forward applies to a note tab".into();
            return;
        }
        let anchor = self
            .workspace
            .tab(&tab)
            .map(|session| session.interaction().viewport_anchor);
        let Some(entry) = (if forward {
            self.nav.go_forward(tab, anchor)
        } else {
            self.nav.go_back(tab, anchor)
        }) else {
            return;
        };
        let target = entry.locator.clone();
        let committed = self.dispatch_layout_result(|revision| LayoutAction::NavigateTab {
            expected_revision: revision,
            tab,
            locator: target,
        });
        // go_back/go_forward already maintain the stacks; only a fresh
        // in-tab replacement (open-in-tab) records a new history branch.
        if committed {
            self.status = if forward {
                "Forward".into()
            } else {
                "Back".into()
            };
        }
    }

    /// Commit the active dialog (W10). Creation and rename run through the
    /// core commands; nothing here touches the filesystem directly.
    pub(super) fn submit_dialog(&mut self) {
        let Some(dialog) = self.dialog.clone() else {
            return;
        };
        match dialog {
            crate::host::dialogs::Dialog::NewNote { path } => {
                let trimmed = path.trim().to_owned();
                if NoteLocator::from_components(trimmed.split('/')).is_err() {
                    return;
                }
                if self
                    .note_candidates()
                    .all()
                    .iter()
                    .any(|candidate| candidate.path().to_string() == trimmed)
                {
                    self.status = "Create refused: a note already exists at this path".into();
                    return;
                }
                let Some(flavite) = &self.flavite else {
                    return;
                };
                let full = self.root.join(&trimmed);
                let request_id = flavite.command_registry().next_request_id();
                let invocation = Invocation::new(
                    request_id,
                    "note.create",
                    serde_json::json!(full),
                    Origin::Gui,
                );
                match flavite.execute(invocation) {
                    ExecutionResult::Pending { request_id } => {
                        self.operations.accept(request_id, "note.create");
                        self.status = format!("Creating {}…", trimmed);
                        self.dialog = None;
                    }
                    ExecutionResult::Local(LocalResult::Error(error)) => {
                        self.status = format!("Could not create the note: {}", error.message);
                    }
                    ExecutionResult::Rejected(rejected) => {
                        self.status = format!("Create rejected: {:?}", rejected.reason);
                    }
                    _ => {
                        self.status = "Create is unavailable right now".into();
                    }
                }
            }
            crate::host::dialogs::Dialog::Rename { from, to, tier } => {
                let trimmed = to.trim().to_owned();
                let Ok(target) = NoteLocator::from_components(trimmed.split('/')) else {
                    return;
                };
                // Keyboard submit bypasses the dialog button guard; the same
                // validation runs here so a collision never dispatches.
                let collides = target == from
                    || self
                        .note_candidates()
                        .all()
                        .iter()
                        .any(|candidate| candidate.path().to_string() == trimmed);
                if collides {
                    self.status = "Rename refused: the destination already exists".into();
                    return;
                }
                let Some(flavite) = &self.flavite else {
                    return;
                };
                // Read rename_behavior from the resolved settings (RFC-0007 S3)
                let strategy = if let Ok(stored) = flavite.settings_read() {
                    let value = stored.resolved.get("vault.rename_behavior");
                    value
                        .and_then(|v| v.as_str().map(|s| s.to_owned()))
                        .unwrap_or_else(|| "rewrite".to_owned())
                } else {
                    "rewrite".to_owned()
                };
                let request_id = flavite.command_registry().next_request_id();
                let invocation = Invocation::new(
                    request_id,
                    "note.rename",
                    serde_json::json!({
                        "from": self.root.join(from.components().join("/")),
                        "to": self.root.join(target.components().join("/")),
                        "strategy": strategy,
                    }),
                    Origin::Gui,
                );
                let _ = tier;
                match flavite.execute(invocation) {
                    ExecutionResult::Pending { request_id } => {
                        self.operations.accept(request_id, "note.rename");
                        self.status = "Renaming with inbound-link rewrite…".into();
                        self.dialog = None;
                    }
                    ExecutionResult::Local(LocalResult::Error(error)) => {
                        self.status = format!("Rename failed: {}", error.message);
                    }
                    _ => {
                        self.status = "Rename is unavailable right now".into();
                    }
                }
            }
            crate::host::dialogs::Dialog::About => {
                self.dialog = None;
            }
            // W12 dialogs resolve through their own messages; Enter runs
            // the primary action where it is safe (never a destructive one).
            crate::host::dialogs::Dialog::RecoveryOffer { path } => {
                self.resolve_recovery(&path, true);
            }
            crate::host::dialogs::Dialog::Merge { .. } => self.apply_prepared_merge(),
            crate::host::dialogs::Dialog::ShutdownTimeout { .. } => {
                let _ = self.update_shutdown(crate::host::shutdown::ShutdownMessage::KeepWaiting);
            }
            crate::host::dialogs::Dialog::Close { .. }
            | crate::host::dialogs::Dialog::Conflict { .. } => {
                self.dialog = None;
                self.settings.capture = None;
            }
        }
    }

    /// Open a note picked through the native file dialog, when it lives in
    /// this vault. Foreign paths are refused honestly (never guessed).
    /// Open a note picked through the native file dialog, when it lives in
    /// this vault. Foreign paths are refused honestly (never guessed).
    pub fn open_picked_note(&mut self, picked: Option<std::path::PathBuf>) {
        let Some(path) = picked else {
            return;
        };
        let Ok(relative) = path.strip_prefix(&self.root) else {
            self.status = "That file is outside this vault".into();
            return;
        };
        match NoteLocator::from_relative(relative) {
            Ok(locator) => {
                self.open_intent(crate::host::open_intents::OpenIntent::reuse(locator, None))
            }
            Err(error) => self.status = format!("Cannot open that file: {error}"),
        }
    }

    /// Restore one local-history snapshot into the open note buffer (W10):
    /// one guarded, undoable Session edit; disk is written only on save.
    pub(super) fn restore_history_snapshot(&mut self, tab: TabId, hash: &str) {
        let Some(locator) = self
            .workspace
            .tab(&tab)
            .and_then(|session| match session.kind() {
                flavite_workspace::ViewKind::History(locator) => Some(locator.clone()),
                _ => None,
            })
        else {
            return;
        };
        let Some(flavite) = &self.flavite else {
            return;
        };
        // The API owns open-buffer lookup (open_source_view), keyed by the
        // vault-relative path: the restore targets the exact live buffer and
        // revision it reports.
        let relative = locator.to_path(std::path::Path::new(""));
        let Some(view) = flavite.open_source_view(&relative) else {
            self.status = "Open the note before restoring a snapshot".into();
            return;
        };
        let request_id = flavite.command_registry().next_request_id();
        let invocation = Invocation::new(
            request_id,
            "note.restore_history",
            serde_json::json!({
                "path": self.root.join(&relative),
                "buffer_id": view.buffer_id,
                "revision": view.revision,
                "hash": hash,
            }),
            Origin::Gui,
        );
        match flavite.execute(invocation) {
            ExecutionResult::Local(LocalResult::Success(success)) => {
                let revision = success
                    .data
                    .get("revision")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default();
                self.status = format!("Snapshot restored at revision {revision} (undoable)");
            }
            ExecutionResult::Local(LocalResult::Error(error)) => {
                self.status = format!("Restore failed: {}", error.message);
            }
            ExecutionResult::Rejected(rejected) => {
                self.status = format!("Restore rejected: {:?}", rejected.reason);
            }
            ExecutionResult::ActionRequired { code, .. } => {
                self.status = format!("Restore needs attention: {code}");
            }
            _ => {
                self.status = "Restore is unavailable right now".into();
            }
        }
    }

    /// The note catalog snapshot for views and the picker.
    #[must_use]
    pub fn catalog(&self) -> &[NoteCatalogEntry] {
        &self.catalog_host.entries
    }

    /// The group displaying a tab, if any.
    #[must_use]
    pub fn group_of(&self, tab: TabId) -> Option<GroupId> {
        self.workspace.group_of(tab)
    }

    /// The palette candidate snapshot (host + core commands).
    #[must_use]
    pub fn palette_snapshot(&self) -> Vec<flavite_api::CommandSpec> {
        self.palette_matches()
    }

    /// The selected palette row clamped to the candidate list.
    #[must_use]
    pub fn palette_selection(&self, candidate_count: usize) -> usize {
        self.palette_selected.min(candidate_count.saturating_sub(1))
    }

    /// The current palette query text.
    #[must_use]
    pub fn palette_query_text(&self) -> &str {
        &self.palette_query
    }

    /// Current source text of a note tab, if its buffer is installed.
    #[must_use]
    pub fn note_state_text(&self, tab: TabId) -> Option<String> {
        let buffer = self.notes.state(&tab)?.buffer?;
        self.note_text(buffer)
    }

    /// Shared immutable editor snapshot for a note tab.
    #[must_use]
    /// The live source-format descriptor for a tab's buffer (§6.10).
    pub fn note_source_format(&self, tab: TabId) -> Option<flavite_api::SourceFormat> {
        let buffer = self.notes.state(&tab)?.buffer?;
        self.flavite
            .as_ref()?
            .get_shared_buffer_view(flavite_buffer::BufferId::from(buffer), None)
            .ok()
            .map(|view| view.source_format)
    }

    pub fn note_editor_view(&self, tab: TabId) -> Option<EditorView> {
        let buffer = self.notes.state(&tab)?.buffer?;
        let view = self
            .flavite
            .as_ref()?
            .get_shared_buffer_view(flavite_buffer::BufferId::from(buffer), None)
            .ok()?;
        Some(EditorView::from(&view))
    }

    /// Host-acknowledged input to restore into a new widget runtime.
    #[must_use]
    pub fn editor_interaction_snapshot(&self, tab: TabId) -> Option<EditorInteractionSnapshot> {
        let view = self.note_editor_view(tab)?;
        let logical = self.workspace.tab(&tab)?.interaction();
        let selection = logical
            .selections
            .get(
                logical
                    .primary
                    .min(logical.selections.len().saturating_sub(1)),
            )
            .copied()
            .unwrap_or_default();
        Some(EditorInteractionSnapshot {
            sequence: logical.sequence,
            buffer_id: view.buffer_id,
            revision: view.revision,
            caret: selection.head,
            selection: (selection.anchor, selection.head),
            primary: logical
                .primary
                .min(logical.selections.len().saturating_sub(1)),
            selections: logical
                .selections
                .iter()
                .enumerate()
                .map(|(id, selection)| [id, selection.anchor, selection.head])
                .collect(),
            viewport_anchor: logical.viewport_anchor,
            focused: logical.focused,
            composing: logical.composition == flavite_workspace::CompositionState::Active,
        })
    }

    /// The buffer state chip label for a note tab ("Clean"/"Dirty"/…).
    #[must_use]
    pub fn note_buffer_state(&self, tab: TabId) -> Option<flavite_buffer::state::BufferState> {
        self.note_editor_view(tab).map(|view| view.state)
    }

    /// Visible, identity-safe description of the insertion authority.
    #[must_use]
    pub fn writing_target_label(&self) -> String {
        if self.workspace.writing_target().is_none() {
            return "Writing target: none — focus an editor caret".into();
        }
        // One validation authority: the same predicate the pump revalidates
        // and the insertion gesture consumes (no divergent validity views).
        let Some((tab, ..)) = self.valid_writing_target() else {
            return "Writing target: invalid — place the caret again".into();
        };
        let title = self
            .notes
            .locator_of(tab)
            .map(|locator| locator.title().to_owned())
            .unwrap_or_else(|| "note".into());
        format!("Writing target: {title}")
    }

    /// Pending operation count.
    #[must_use]
    pub fn pending_operations(&self) -> usize {
        self.operations.pending().count()
    }

    /// Host-side count of terminal outcomes displaced by capacity pressure.
    #[must_use]
    pub fn operation_history_overflowed(&self) -> u64 {
        self.operations.terminal_overflowed()
    }

    /// Current reconcile progress.
    #[must_use]
    pub fn reconcile_progress(&self) -> Option<(u32, u32)> {
        self.reconcile_progress
    }

    /// The status line text.
    #[must_use]
    pub fn status_text(&self) -> &str {
        &self.status
    }

    /// The catalog's last acquisition error, if any (visible text pattern
    /// backed by the ticketed status machine).
    #[must_use]
    pub fn catalog_error(&self) -> Option<&str> {
        match &self.catalog_host.catalog_status {
            CatalogStatus::Failed { message } => Some(message),
            _ => None,
        }
    }

    /// The catalog acquisition state (ticketed; RFC-0004 §6.4).
    #[must_use]
    pub const fn catalog_status(&self) -> &CatalogStatus {
        &self.catalog_host.catalog_status
    }

    /// The vault root (locators join against it).
    #[must_use]
    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    /// Current logical window size.
    #[must_use]
    pub const fn window_size(&self) -> iced::Size {
        self.window_size
    }

    /// Whether the window is currently maximized (client-side chrome).
    #[must_use]
    pub const fn window_maximized(&self) -> bool {
        self.window_maximized
    }

    /// The group owning the focused tab.
    #[must_use]
    pub fn focused_group(&self) -> Option<GroupId> {
        self.workspace.focused_group()
    }

    /// Whether the vault navigator is open. The device preferences carry
    /// the persisted presentation state.
    #[must_use]
    pub fn sidebar_open(&self) -> bool {
        self.appearance.sidebar_open()
    }

    /// The navigator's effective width in logical pixels: the live drag
    /// preview while resizing, otherwise the stored preference.
    #[must_use]
    pub fn sidebar_width(&self) -> f32 {
        self.sidebar_width_preview
            .unwrap_or_else(|| f32::from(self.appearance.sidebar_width()))
    }

    /// Flip the navigator and store the new state quietly: the status line
    /// keeps whatever it was reporting.
    pub fn toggle_sidebar(&mut self) {
        let open = !self.appearance.sidebar_open();
        self.set_sidebar_open(open);
    }

    /// Store the navigator's open flag through the settings funnel
    /// (RFC-0007 S7: one edit pipeline; the status line keeps whatever it
    /// was reporting, so a quiet flip is a quiet funnel write).
    pub fn set_sidebar_open(&mut self, open: bool) {
        if self.appearance.sidebar_open() != open {
            let previous = self.status.clone();
            let outcome = self.apply_setting("sidebar.open", SettingValue::Bool(open));
            let _ = outcome;
            // A quiet flip: success keeps the status line as it was; a
            // refusal (read-only vault) surfaces through the funnel.
            if !self.status.starts_with("settings_read_only")
                && !self.status.starts_with("Attach a vault")
            {
                self.status = previous;
            }
        }
    }

    /// Navigation tools belong beside the graph, in the document area.
    pub fn navigation_group(&self) -> Option<GroupId> {
        self.workspace
            .document_anchor()
            .and_then(|tab| self.workspace.group_of(tab))
            .or_else(|| {
                self.workspace.group_order().into_iter().find(|group| {
                    self.workspace
                        .group(group)
                        .and_then(|g| self.workspace.tab(&g.active()))
                        .is_some_and(|tab| {
                            !matches!(tab.kind(), flavite_workspace::ViewKind::Graph(_))
                        })
                })
            })
            .or_else(|| self.focused_group())
    }

    /// The manually maximized group.
    #[must_use]
    pub fn maximized_group(&self) -> Option<GroupId> {
        self.workspace.maximized_group()
    }

    /// The next or previous group in stable traversal order.
    #[must_use]
    pub fn next_group_of(&self, from: GroupId, forward: bool) -> Option<GroupId> {
        let order = self.workspace.group_order();
        let position = order.iter().position(|group| *group == from)?;
        let next = if forward {
            (position + 1) % order.len()
        } else {
            (position + order.len() - 1) % order.len()
        };
        order.get(next).copied()
    }

    /// The rendered text of a ready note tab, for the semantic tree.
    #[must_use]
    pub fn note_text(&self, buffer: u64) -> Option<String> {
        let flavite = self.flavite.as_ref()?;
        Some(
            flavite
                .get_shared_buffer_view(flavite_buffer::BufferId::from(buffer), None)
                .ok()?
                .text
                .materialize()
                .to_string(),
        )
    }
}
