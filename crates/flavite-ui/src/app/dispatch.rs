use super::*;

impl App {
    /// Commit one reducer outcome, reconciling the adapter and effects.
    pub(super) fn commit(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Committed(commit) => {
                self.workspace = commit.state;
                // Session-local destination memory observes every commit:
                // dead group/tab references drop here (merge/close/restore)
                // and focus recency updates (D-03).
                self.open_memory.observe(&self.workspace);
                // The tab-selection history observes the same commits, so
                // every activation path records uniformly (W10).
                self.tab_nav.observe(&self.workspace);
                self.adapter.reconcile(&self.workspace);
                self.project_geometry();
                let effects = commit.effects;
                self.apply_effects(&effects);
                crate::host::graph::sync_hosts(self);
                self.refresh_semantics();
                // Every committed layout change marks the device-local
                // layout dirty (W06 autosave).
                self.persistence.mark_dirty(Instant::now());
            }
            Outcome::Rejected(error) => {
                self.status = format!("Workspace: {error}");
            }
        }
    }

    /// Build and reduce one layout transaction at the current revision.
    pub fn dispatch_layout(&mut self, build: impl FnOnce(u64) -> LayoutAction) {
        self.dispatch_layout_result(build);
    }

    /// [`Self::dispatch_layout`] reporting whether the transaction committed.
    pub fn dispatch_layout_result(&mut self, build: impl FnOnce(u64) -> LayoutAction) -> bool {
        if self.has_composing_view() {
            self.status = "Finish or cancel text composition before changing the layout".into();
            return false;
        }
        let revision = self.workspace.revision();
        let action = build(revision);
        if !self.layout_fits(&action) {
            self.status = "There is not enough space for that split".into();
            return false;
        }
        let outcome = flavite_workspace::reduce(&self.workspace, action);
        let committed = matches!(outcome, Outcome::Committed(_));
        self.commit(outcome);
        committed
    }

    pub(super) fn has_composing_view(&self) -> bool {
        self.workspace.tabs().any(|(_, view)| {
            view.interaction().composition == flavite_workspace::CompositionState::Active
        })
    }

    /// Route one graph widget message through the host after stale-guard
    /// validation (replaced views and hidden tabs never reach the model).
    pub(super) fn handle_graph_action(
        &mut self,
        tab: TabId,
        incarnation: u64,
        message: crate::graph::renderer::GraphMessage,
        key: flavite_graph::RenderKey,
    ) {
        // Overlays suppress graph pointer input. (The edit/read gate is for
        // note tabs: a Graph view is never a Note, so `is_edit` would drop
        // every action — pan, zoom, selection, insertion — unconditionally.)
        if self.picker.open || self.palette_open || self.strip_menu.is_some() {
            return;
        }
        if !self.is_tab_visible(tab) {
            return;
        }
        let Some(session) = self.workspace.tab(&tab) else {
            return;
        };
        if !matches!(session.kind(), flavite_workspace::ViewKind::Graph(_)) {
            return;
        }
        if session.interaction().incarnation != incarnation {
            self.status = "Ignored input from a replaced graph view".into();
            return;
        }
        // D-02 (S04): navigation pairing is keyed by view incarnation,
        // identity epoch and entity — not every overlay/generation
        // revision. A `Click` release therefore survives a geometry
        // rebuild of the *same* epoch (a click pair may span one), while
        // insertion and drag authorities keep exact frame pairing.
        let navigation_click = matches!(
            &message,
            crate::graph::renderer::GraphMessage::Released {
                kind: crate::graph::renderer::ReleaseKind::Click,
                ..
            }
        );
        let key_current = self.graph.state(tab).is_some_and(|s| {
            s.geometry_key.is_some_and(|current| {
                if navigation_click {
                    key.epoch == current.epoch && key.generation <= current.generation
                } else {
                    key == current
                }
            })
        });
        if navigation_click {
            // D-02 (S04): the hit geometry is frozen for the pair's bounded
            // hold, so a newer semantic frame stays *pending for
            // presentation* (labelled "Updating") instead of discarding the
            // gesture. Navigation pairing keys only on the mounted
            // geometry's identity epoch and the validated incarnation; the
            // activation itself resolves against the current records, so a
            // removed node fails honestly against them. Insertion and drag
            // authorities keep the exact current-frame pairing below.
            if self
                .graph
                .state(tab)
                .is_some_and(|s| key_current && !s.filter.expanded)
            {
                crate::host::graph::handle_message(self, tab, message);
            } else {
                self.graph.stale_discards_total += 1;
            }
            return;
        }
        if self
            .graph
            .state(tab)
            .is_none_or(|s| s.filter.expanded || s.updating || s.stale || !key_current)
            || self
                .flavite
                .as_ref()
                .is_none_or(|api| !api.graph_is_current())
        {
            self.graph.stale_discards_total += 1;
            return;
        }
        crate::host::graph::handle_message(self, tab, message);
    }

    pub(super) fn apply_effects(&mut self, effects: &[Effect]) {
        for effect in effects {
            match effect {
                Effect::ViewAttached { tab, kind } => {
                    if let flavite_workspace::ViewKind::Graph(view) = kind {
                        self.graph.attach(*tab, view);
                    }
                    if let flavite_workspace::ViewKind::History(locator) = kind {
                        crate::views::history::load(self, *tab, locator);
                    }
                    if let flavite_workspace::ViewKind::Note(note) = kind {
                        let locator = note.locator().clone();
                        self.nav.seed(*tab, locator.clone());
                        // In-place navigation (W10 NavigateTab) re-attaches a
                        // tab that already holds a lease for the replaced
                        // note; release the old lease before reserving.
                        if self.notes.locator_of(*tab).is_some() {
                            self.input_chains.remove(tab);
                            self.notes.detach(*tab);
                        }
                        let (tab, incarnation, decision) = self.notes.attach(*tab, locator.clone());
                        if let Err(error) =
                            self.workspace.install_view_incarnation(tab, incarnation)
                        {
                            self.status = format!("Could not install editor incarnation: {error}");
                            self.notes.detach(tab);
                            continue;
                        }
                        match decision {
                            AttachDecision::IssueOpen => self.open_note_tab(tab, &locator),
                            // The document's buffer is already installed: the
                            // reopened lease resolves immediately.
                            AttachDecision::Ready => {
                                self.dispatch_layout(|revision| LayoutAction::NoteLoadReady {
                                    expected_revision: revision,
                                    tab,
                                });
                            }
                            // A shared flight completion installs the buffer
                            // for every waiting lease at once.
                            AttachDecision::FlightPending => {}
                        }
                    }
                }
                Effect::ViewDetached { tab, .. } => {
                    if let Some(api) = &self.flavite {
                        api.release_editor_view(tab.raw());
                    }
                    self.input_chains.remove(tab);
                    self.notes.detach(*tab);
                    self.contexts.detach(*tab);
                    self.graph.detach(*tab);
                    self.search.detach(*tab);
                    self.search_focus_tried.remove(tab);
                    self.history.detach(*tab);
                    self.nav.detach(*tab);
                    self.notes_filters.remove(tab);
                    self.file_browser.views.remove(&Some(*tab));
                    if self.file_browser.focused == Some(Some(*tab)) {
                        self.file_browser.focused = None;
                    }
                    if let Some(api) = self.flavite.as_ref() {
                        api.graph_release_scope(tab.raw());
                    }
                }
                Effect::NoteLoadChanged { tab, load } => {
                    if *load == flavite_workspace::NoteLoad::Ready
                        && let Some(view) = self.note_editor_view(*tab)
                        && self
                            .workspace
                            .tab(tab)
                            .is_some_and(|view| view.interaction().buffer_id.is_none())
                        && let Some(api) = &self.flavite
                        && let Err(error) = api.initialize_editor_view(
                            &mut self.workspace,
                            *tab,
                            view.buffer_id,
                            view.revision,
                            &view.text.materialize(),
                        )
                    {
                        self.status = error.into();
                    }
                }
                Effect::ContextRebound { .. } => {}
            }
        }
        self.reconcile_contexts();
    }

    /// Re-resolve every context tool against the router and submit queries
    /// for changed sources. Busy admission is recorded, never lost.
    pub(crate) fn reconcile_contexts(&mut self) {
        let stale: Vec<_> = self
            .workspace
            .tabs()
            .filter_map(|(tab, _)| match self.contexts.state(tab) {
                Some(crate::host::context::ToolState::Ready(
                    crate::host::context::ToolContent::Document(doc),
                )) if !crate::host::reading::current(self, doc) => Some(*tab),
                _ => None,
            })
            .collect();
        for tab in stale {
            self.contexts.invalidate(tab);
        }
        let Some(flavite) = &self.flavite else {
            return;
        };
        for (tab, session) in self.workspace.tabs() {
            if !self.is_tab_visible(*tab)
                && !matches!(session.kind(), flavite_workspace::ViewKind::Backlinks(_))
            {
                self.contexts.detach(*tab);
                continue;
            }
            let backlinks = match session.kind() {
                flavite_workspace::ViewKind::Preview(_)
                | flavite_workspace::ViewKind::Outline(_)
                | flavite_workspace::ViewKind::Properties(_) => false,
                flavite_workspace::ViewKind::Backlinks(_) => true,
                _ => continue,
            };
            if self.contexts.incarnation_of(tab).is_none() {
                self.contexts
                    .attach(*tab, session.interaction().incarnation, backlinks);
            }
            let Some(binding) = self.workspace.binding_of(tab) else {
                continue;
            };
            let source = flavite_workspace::ContextRouter::resolve(&self.workspace, binding);
            if let Some(job) = self.contexts.rebind(*tab, &source) {
                let payload = if job.backlinks {
                    flavite_api::QueryPayload::Backlinks {
                        path: job.path.clone(),
                    }
                } else {
                    flavite_api::QueryPayload::Read {
                        path: job.path.clone(),
                        expected_buffer: None,
                    }
                };
                match flavite.query_service().submit(
                    job.tab.raw(),
                    job.incarnation,
                    job.binding_sequence,
                    payload,
                ) {
                    Ok(token) => {
                        self.contexts.submitted(
                            job.tab,
                            job.binding_sequence,
                            token.request_sequence,
                        );
                    }
                    Err(_) => self.contexts.busy(job.tab, job.binding_sequence),
                }
            }
        }
    }

    pub(super) fn handle_editor_action(
        &mut self,
        tab: TabId,
        incarnation: u64,
        action: EditorAction,
    ) {
        if self.picker.open
            || self.palette_open
            || self.strip_menu.is_some()
            || !crate::host::reading::is_edit(self, tab)
        {
            return;
        }
        if !self.is_tab_visible(tab) {
            return;
        }
        if self.notes.incarnation(tab) != Some(incarnation)
            || self
                .workspace
                .tab(&tab)
                .is_none_or(|view| view.interaction().incarnation != incarnation)
        {
            self.status = "Ignored input from a replaced editor view".into();
            return;
        }
        match action {
            EditorAction::Complete {
                buffer_id,
                expected_revision,
                start,
                end,
                prefix,
                candidate,
            } => {
                if self.context_mode.mode(tab) == flavite_edit_context::ContextMode::Command {
                    return;
                }
                let valid = self.valid_writing_target().is_some_and(
                    |(source_tab, source_incarnation, buffer, revision, caret)| {
                        (source_tab, source_incarnation, buffer, revision, caret)
                            == (tab, incarnation, buffer_id, expected_revision, end)
                    },
                );
                let Some(view) = self.note_editor_view(tab) else {
                    return;
                };
                if !valid || view.text.materialize().get(start..end) != Some(prefix.as_str()) {
                    self.status =
                        "Completion source changed; place the caret and choose again".into();
                    return;
                }
                let Ok(locator) =
                    NoteLocator::from_relative(std::path::Path::new(&candidate.target))
                else {
                    self.status = "Completion target cannot be represented".into();
                    return;
                };
                self.request_link_insert_expected(
                    locator,
                    candidate.identity,
                    Some(flavite_api::CompletionRequest { start, end, prefix }),
                );
            }
            EditorAction::Interaction(snapshot) => {
                if snapshot.composing
                    && self.context_mode.mode(tab) == flavite_edit_context::ContextMode::Command
                {
                    return;
                }
                let Some(current) = self.note_editor_view(tab) else {
                    return;
                };
                if snapshot.buffer_id == current.buffer_id
                    && snapshot.revision < current.revision
                    && !snapshot.focused
                {
                    // A toolbar click can release focus from the previous
                    // frame after a history receipt installed newer text.
                    // That old blur cannot retire the acknowledged source.
                    return;
                }
                if snapshot.buffer_id != current.buffer_id || snapshot.revision != current.revision
                {
                    self.input_chains.remove(&tab);
                    self.status =
                        "Editor input was stale; the current caret state was restored".into();
                    return;
                }
                let members: Vec<flavite_workspace::CommittedSelection> = snapshot
                    .selections
                    .iter()
                    .map(|&[_, anchor, head]| {
                        flavite_workspace::CommittedSelection::new(anchor, head)
                    })
                    .collect();
                let members = if members.is_empty() {
                    vec![flavite_workspace::CommittedSelection::new(
                        snapshot.selection.0,
                        snapshot.selection.1,
                    )]
                } else {
                    members
                };
                if snapshot.focused
                    && self
                        .workspace
                        .tab(&tab)
                        .is_some_and(|v| v.interaction().selections != members)
                {
                    crate::host::context_mode::selection_changed(self, tab);
                }
                let mut interaction = self
                    .workspace
                    .tab(&tab)
                    .expect("tab verified above")
                    .interaction()
                    .clone();
                let previous_buffer = interaction.buffer_id;
                interaction.buffer_id = Some(snapshot.buffer_id);
                interaction.revision = snapshot.revision;
                interaction.sequence = snapshot.sequence;
                interaction.selections = members;
                // The widget's primary member rides the snapshot (E-4/FR-4);
                // clamped when a shrunken set cannot name it.
                interaction.primary = snapshot
                    .primary
                    .min(interaction.selections.len().saturating_sub(1));
                interaction.viewport_anchor = snapshot.viewport_anchor;
                interaction.composition = if snapshot.composing {
                    flavite_workspace::CompositionState::Active
                } else {
                    flavite_workspace::CompositionState::Idle
                };
                interaction.focused = snapshot.focused;
                if snapshot.focused {
                    if self.workspace.focused_tab() != tab {
                        self.dispatch_layout(|revision| LayoutAction::ActivateTab {
                            expected_revision: revision,
                            tab,
                        });
                    }
                    self.workspace.release_editor_focus(Some(tab));
                }
                if let Err(error) =
                    self.acknowledge_editor_interaction(interaction, &current.text.materialize())
                {
                    self.status = format!("Editor state was not accepted: {error}");
                } else {
                    if snapshot.focused {
                        if let Some(find) = self.note_search.finds.get_mut(&tab) {
                            find.focused = false;
                        }
                        if let Some(replace) = self.note_search.replaces.get_mut(&tab) {
                            replace.focused = false;
                        }
                    }
                    // Context tools resolve by anchor identity: a caret or
                    // selection move within the same buffer does not change
                    // what they display. Re-resolve only when the view took
                    // a different buffer (first acknowledgement, retarget,
                    // or a replaced view).
                    if previous_buffer != Some(snapshot.buffer_id) {
                        self.reconcile_contexts();
                    }
                }
            }
            EditorAction::Navigate {
                buffer_id,
                expected_revision,
                navigation,
            } => {
                if self.context_mode.mode(tab).active() {
                    return;
                }
                let Some(source) = self.note_editor_view(tab) else {
                    self.status = "Edit link: the source note is no longer open".into();
                    return;
                };
                if source.buffer_id != buffer_id || source.revision != expected_revision {
                    self.status = "Edit link: the note changed; click the link again".into();
                    return;
                }
                let resolution = self.flavite.as_ref().and_then(|flavite| {
                    flavite
                        .resolve_note_target(navigation.target.clone(), None)
                        .ok()
                });
                let Some(resolution) = resolution else {
                    self.status =
                        "Edit link: the index is not ready yet; try again after indexing".into();
                    return;
                };
                if resolution.is_ambiguous {
                    self.status =
                        "Edit link: several notes match; pick one in the quick switcher".into();
                    return;
                }
                let Some(target) = resolution.note else {
                    if resolution.is_unresolved && navigation.create_if_unresolved {
                        // Explicit creation on unresolved activation (W10):
                        // the dialog pre-fills the canonical path and the
                        // user confirms; nothing is created implicitly.
                        self.dialog = Some(crate::host::dialogs::offer_create_for_link(
                            &navigation.target,
                        ));
                        self.dialog_focus_pending = true;
                    } else {
                        self.status = "Edit link: the target is not an indexed note".into();
                    }
                    return;
                };
                // The resolver already proved the target entity; decode its
                // native path identity directly instead of consulting the
                // bounded display catalog, which may not contain the note.
                let opened = self.flavite.as_ref().map(|flavite| {
                    flavite
                        .decode_note_path(target.path_native)
                        .map_err(|error| error.to_string())
                        .and_then(|path| NoteLocator::from_relative(&path))
                });
                match opened {
                    Some(Ok(locator)) => {
                        // D-03: edit-link navigation shares the default
                        // destination policy; this tab is only the origin
                        // for the last-resort fallback.
                        self.open_intent(crate::host::open_intents::OpenIntent::reuse(
                            locator,
                            Some(tab),
                        ));
                    }
                    Some(Err(error)) => {
                        self.status =
                            format!("Edit link: the resolved path cannot be opened here: {error}");
                    }
                    None => {
                        self.status =
                            "Edit link: the index is not ready yet; try again after indexing"
                                .into();
                    }
                }
            }
            edit_or_history => {
                if crate::host::context_mode::too_narrow(self, tab)
                    || (self.context_mode.mode(tab) == flavite_edit_context::ContextMode::Command
                        && matches!(edit_or_history, EditorAction::Edit { .. }))
                {
                    self.context_mode
                        .notice("Commands are active · choose Type to enter text");
                    return;
                }
                let expected_buffer = self.notes.state(&tab).and_then(|state| state.buffer);
                let Some(expected_buffer) = expected_buffer else {
                    self.status = "Editor buffer is not ready".into();
                    return;
                };
                let buffer_matches = match &edit_or_history {
                    EditorAction::Edit { buffer_id, .. }
                    | EditorAction::History { buffer_id, .. } => *buffer_id == expected_buffer,
                    EditorAction::Complete { .. }
                    | EditorAction::Navigate { .. }
                    | EditorAction::Interaction(_) => false,
                };
                if !buffer_matches {
                    self.status = "Editor action targeted a different buffer".into();
                    return;
                }
                // Any mutation changes the authorization revision. A later
                // acknowledged caret event may explicitly establish a new
                // target; the old byte position is never silently rebased.
                self.workspace.invalidate_writing_target(expected_buffer);
                // Any different-origin mutation cancels an outstanding
                // insertion gesture: no auto commit after cancellation.
                self.linking.invalidate_if_source_changed(None);
                let Some(flavite) = &self.flavite else {
                    self.status = "Open a vault before editing".into();
                    return;
                };
                let request_id = flavite.command_registry().next_request_id();
                let Some(target) = crate::host::context_mode::EditorTarget::capture(self, tab)
                else {
                    return;
                };
                let operation = match target.issue_operation(flavite) {
                    Ok(operation) => operation,
                    Err(error) => {
                        self.status = error;
                        return;
                    }
                };
                let Some(mut invocation) = edit_or_history.into_invocation(request_id) else {
                    self.status = "Editor action could not be routed".into();
                    return;
                };
                invocation.args["operation"] =
                    serde_json::to_value(operation).expect("operation DTO");
                match flavite.execute(invocation) {
                    ExecutionResult::Local(LocalResult::Success(success)) => {
                        crate::host::context_mode::install_receipt(self, &target, &success);
                        let revision = success
                            .data
                            .get("revision")
                            .and_then(serde_json::Value::as_u64);
                        self.status = revision.map_or_else(
                            || "Edit applied".into(),
                            |revision| format!("Edited revision {revision}"),
                        );
                    }
                    ExecutionResult::Local(LocalResult::Error(error)) => {
                        self.status = format!("Edit failed: {}", error.message);
                    }
                    ExecutionResult::Rejected(rejected) => {
                        self.status = format!("Edit rejected: {:?}", rejected.reason);
                    }
                    ExecutionResult::Pending { request_id } => {
                        self.operations.accept(request_id, "editor mutation");
                        self.status = "Editor mutation pending".into();
                    }
                    ExecutionResult::ActionRequired { code, data, .. } => {
                        self.status = format!("Edit needs attention: {code}");
                        if code == "encoding-unencodable" {
                            // §6.10: an unencodable draft stays intact; the
                            // repair (explicit convert) is offered in view.
                            let tab = self.workspace.focused_tab();
                            let path = self
                                .note_editor_view(tab)
                                .map(|view| view.path.clone())
                                .unwrap_or_default();
                            let payload = data
                                .as_ref()
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            self.encoding.record(tab, code, payload, path);
                        }
                    }
                    ExecutionResult::Superseded { by_request, .. } => {
                        self.status = format!("Edit superseded by request {by_request}");
                    }
                    ExecutionResult::Local(LocalResult::Void) => {
                        self.status = "Editor command completed".into();
                    }
                }
            }
        }
    }

    /// Issue the async open for one note tab (RFC-0003 §8.3 cold open).
    pub(super) fn open_note_tab(&mut self, tab: TabId, locator: &NoteLocator) {
        let Some(flavite) = &self.flavite else {
            return;
        };
        let path = locator.to_path(&self.root);
        let request_id = flavite.command_registry().next_request_id();
        let invocation = Invocation::new(
            request_id,
            "note.open",
            serde_json::json!({ "path": path, "policy": "existing_only" }),
            Origin::Gui,
        );
        match flavite.execute(invocation) {
            ExecutionResult::Pending { request_id } => {
                self.operations.accept(request_id, "note.open");
                self.notes.track_request(tab, request_id);
            }
            ExecutionResult::Local(LocalResult::Success(success)) => {
                let buffer = success
                    .data
                    .get("buffer_id")
                    .and_then(serde_json::Value::as_u64);
                self.notes.ready(tab, buffer);
                self.dispatch_layout(|revision| LayoutAction::NoteLoadReady {
                    expected_revision: revision,
                    tab,
                });
            }
            ExecutionResult::Local(LocalResult::Error(error)) => {
                self.status = format!(
                    "Could not open {}: {}",
                    locator.components().join("/"),
                    error.message
                );
                self.dispatch_layout(|revision| LayoutAction::NoteLoadFailed {
                    expected_revision: revision,
                    tab,
                });
            }
            ExecutionResult::Rejected(rejected) => {
                self.status = format!(
                    "Could not open {}: {:?}",
                    locator.components().join("/"),
                    rejected.reason
                );
                self.dispatch_layout(|revision| LayoutAction::NoteLoadFailed {
                    expected_revision: revision,
                    tab,
                });
            }
            ExecutionResult::ActionRequired { code, data, .. } => {
                // §6.10: an undecodable/ambiguous source is a typed encoding
                // decision, surfaced per tab instead of a blank editor.
                if code == "encoding-choice-required" {
                    let payload = data
                        .as_ref()
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    self.encoding.record(tab, code.to_owned(), payload, path);
                    self.status = "Encoding choice required: pick an explicit format".into();
                } else {
                    self.status = format!("Open needs attention: {code}");
                }
                self.dispatch_layout(|revision| LayoutAction::NoteLoadFailed {
                    expected_revision: revision,
                    tab,
                });
            }
            ExecutionResult::Superseded { by_request, .. } => {
                self.status = format!("Open superseded by request {by_request}");
                self.dispatch_layout(|revision| LayoutAction::NoteLoadFailed {
                    expected_revision: revision,
                    tab,
                });
            }
            ExecutionResult::Local(LocalResult::Void) => {
                self.dispatch_layout(|revision| LayoutAction::NoteLoadFailed {
                    expected_revision: revision,
                    tab,
                });
            }
        }
    }

    /// Route one typed open intent through the D-03 destination policy
    /// (RFC-0006 S04): the single navigation authority, shared by every
    /// surface. There is no global first-map-match open anymore.
    pub fn open_intent(&mut self, intent: crate::host::open_intents::OpenIntent) {
        crate::host::open_intents::open(self, intent);
    }

    /// The monotonic millisecond clock for the pure statechart's burst
    /// window (X07). Injected once per App; the host forwards it to
    /// [`flavite_edit_context::reduce`] on every event.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }
}
