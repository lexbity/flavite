use super::commands::ratio_to_ppm;
use super::*;

impl App {
    pub(super) fn handle_mouse(&mut self, event: iced::mouse::Event) {
        match event {
            iced::mouse::Event::CursorMoved { position } => {
                self.pointer = Some(position);
                if let Some(split) = self.resizing_split
                    && let Some(ratio) = self.pointer_resize_ratio(split, position)
                    && self.resize_preview.get(&split) != Some(&ratio_to_ppm(ratio))
                {
                    self.resize_preview.insert(split, ratio_to_ppm(ratio));
                    self.pointer_feedback = true;
                }
                if self.resizing_sidebar {
                    let width = position
                        .x
                        .clamp(f32::from(MIN_SIDEBAR_WIDTH), f32::from(MAX_SIDEBAR_WIDTH));
                    if self.sidebar_width_preview != Some(width) {
                        self.sidebar_width_preview = Some(width);
                        self.pointer_feedback = true;
                    }
                }
                let was_dragging = self.gesture.dragging();
                self.gesture.moved(position);
                if self.gesture.dragging() {
                    if !was_dragging {
                        // The drag began: drop-zone overlays appear.
                        self.pointer_feedback = true;
                    }
                    let target = self.dock_target(position);
                    if let Some(target) = target
                        && self
                            .gesture
                            .dragged_tab()
                            .is_some_and(|tab| !self.drop_allowed(tab, target))
                    {
                        self.status = "This split needs more space or another tab".into();
                        self.pointer_feedback = true;
                    }
                    self.gesture.set_target(target);
                }
            }
            iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left) => {
                if let Some((tab, target)) = self.gesture.release() {
                    if self.drag_revision == Some(self.workspace.revision())
                        && self.drop_allowed(tab, target)
                    {
                        self.dispatch_layout(|revision| LayoutAction::MoveTab {
                            expected_revision: revision,
                            tab,
                            target: target.layout_target(),
                        });
                    }
                    self.drag_revision = None;
                }
                if let Some(split) = self.resizing_split.take()
                    && let Some(ppm) = self.resize_preview.remove(&split)
                {
                    self.dispatch_layout(|revision| LayoutAction::ResizeSplit {
                        expected_revision: revision,
                        split,
                        desired_ratio_ppm: ppm,
                    });
                }
                if self.resizing_sidebar {
                    self.resizing_sidebar = false;
                    if let Some(width) = self.sidebar_width_preview.take() {
                        let stored = width
                            .round()
                            .clamp(f32::from(MIN_SIDEBAR_WIDTH), f32::from(MAX_SIDEBAR_WIDTH))
                            as u16;
                        if stored != self.appearance.sidebar_width() {
                            let previous = self.status.clone();
                            let _ = self.apply_setting(
                                "sidebar.width",
                                SettingValue::Int(i64::from(stored)),
                            );
                            // A quiet commit: success keeps the status
                            // line as it was; refusals surface.
                            if !self.status.starts_with("settings_read_only")
                                && !self.status.starts_with("Attach a vault")
                            {
                                self.status = previous;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Process vault events and completions on the host pump. Presentation
    /// never gates core progress (FR-28).
    pub(super) fn pump(&mut self) {
        crate::host::catalog::poll(self);
        self.admit_link_verdict_queries();
        let drained = {
            let Some(flavite) = &self.flavite else {
                return;
            };
            flavite.pump();
            let mut refresh_catalog = false;
            let credits = NOTICE_CREDIT_CAPACITY.saturating_sub(self.notices.len());
            let mut events = Vec::new();
            for delivery in flavite.poll_events(credits) {
                let event = delivery.event;
                if let flavite_api::Event::ReconcileProgress { done, total } = &event {
                    self.reconcile_progress = (*done < *total).then_some((*done, *total));
                }
                // W12: a recovery offer is presentation, never mutation —
                // the dialog offers restore/discard explicitly (D-12).
                if let flavite_api::Event::RecoveryOffer { note_path, .. } = &event
                    && self.dialog.is_none()
                {
                    self.dialog = Some(crate::host::dialogs::Dialog::RecoveryOffer {
                        path: note_path.clone(),
                    });
                }
                // A conflicted buffer surfaces its resolution dialog once;
                // resolution stays explicit (no notice-driven mutation).
                if let flavite_api::Event::Conflict { note_path, .. } = &event
                    && self.dialog.is_none()
                    && let Some(tab) = self.tab_for_note_path(note_path)
                {
                    self.dialog = Some(crate::host::dialogs::Dialog::Conflict { tab });
                }
                if matches!(&event, flavite_api::Event::VaultChanged { .. }) {
                    refresh_catalog = true;
                    // Saved content changed: previews and backlinks re-query.
                    self.contexts.invalidate_all();
                    // No graph pulse: the writer-side generation broadcast
                    // (RFC-0005 S1/S5) wakes the feed service directly —
                    // the UI relay retired with the poll cadence.
                }
                // S4: a contained vault-session panic is an operator-grade
                // signal — warn on stderr (the crate's host-side channel,
                // cf. host/env.rs) and surface on the status line. The
                // session stays operable; the host decides whether to
                // continue or restart.
                if let flavite_api::Event::SessionPanicked {
                    message,
                    panics_total,
                    ..
                } = &event
                {
                    eprintln!(
                        "warning: vault session contained an internal panic (#{panics_total}): {message}"
                    );
                    self.status = format!("Recovered from an internal error: {message}");
                }
                events.push(format!("{}: {event:?}", event.event_type()));
                if let Some(id) = delivery.notice_id {
                    self.notices.push_back(NoticePresentation { id, event });
                }
            }
            let completions = flavite.drain_operation_completions();
            if refresh_catalog {
                // Scoped borrow ends before mutation below.
                self.note_vault_changed_pulse();
            }
            (events, completions)
        };
        let (_events, completions) = drained;
        // W10: admit debounced search submissions whose window elapsed.
        let search_incarnations: BTreeMap<TabId, u64> = self
            .search
            .tabs
            .keys()
            .copied()
            .filter_map(|tab| {
                let incarnation = self
                    .workspace
                    .tab(&tab)
                    .map(|session| session.interaction().incarnation)?;
                Some((tab, incarnation))
            })
            .collect();
        let search_api = self.flavite.as_ref();
        self.search.admit_due(search_api, &search_incarnations);
        self.replace.admit_due(self.flavite.as_ref());
        // Retain replace host state only for live tabs; a closed tab drops
        // its finder/preview sessions.
        {
            let closed: Vec<TabId> = self
                .replace
                .tabs
                .keys()
                .copied()
                .filter(|tab| {
                    *tab != crate::host::vault_search::SIDEBAR_SEARCH
                        && self.workspace.tab(tab).is_none()
                })
                .collect();
            for tab in closed {
                self.replace.detach(tab, self.flavite.as_ref());
            }
        }
        let query_outcomes = self
            .flavite
            .as_ref()
            .map_or_else(Vec::new, |api| api.query_service().drain());
        {
            // Context query results: late or superseded tokens are dropped
            // by the registry, so a rebind or replaced view is never
            // repainted by an older query.
            for outcome in query_outcomes {
                if outcome.token.purpose == flavite_api::QueryPurpose::Catalog
                    && outcome.token.context_tab == flavite_api::CATALOG_CONTEXT_TAB
                {
                    self.apply_catalog_outcome(&outcome.result);
                    continue;
                }
                if crate::host::file_browser::observe(self, &outcome) {
                    continue;
                }
                if self.replace.observe_query(&outcome) {
                    continue;
                }
                if self.observe_link_verdicts(&outcome) {
                    continue;
                }
                if crate::host::reading::observe(self, &outcome)
                    || crate::host::occurrences::observe(self, &outcome)
                    || self.search.observe(&outcome)
                {
                    continue;
                }
                if let flavite_api::ContextQueryResult::Document(doc) = &outcome.result {
                    crate::host::reading::cache_images(self, doc);
                }
                let _ = self.contexts.observe(
                    TabId::from_raw(outcome.token.context_tab),
                    outcome.token.incarnation,
                    outcome.token.binding_sequence,
                    outcome.token.request_sequence,
                    &outcome.result,
                );
            }
        }
        self.operations.ingest(&completions);
        // Turn budget (NFR-08): route a bounded number of completions per
        // pump; the remainder waits in the backlog for the next tick, typed
        // and lossless in the ledger.
        let mut queue = std::mem::take(&mut self.completion_backlog);
        queue.extend(completions);
        for _ in 0..MAX_COMPLETION_ROUTING_PER_PUMP {
            let Some(completion) = queue.pop_front() else {
                break;
            };
            self.route_completion(completion);
        }
        self.completion_backlog = queue;
        self.reconcile_contexts();
        crate::host::reading::sync(self);
        crate::host::note_search::sync(self);
        self.persist_workspace_layout();
        if let Some(target) = self.workspace.writing_target() {
            let remains_current = self.valid_writing_target().is_some();
            if !remains_current {
                self.workspace.invalidate_writing_target(target.buffer_id);
            }
        }
        // A prepared gesture whose source caret/revision moved is cancelled,
        // never committed (§9: no auto commit after cancellation).
        self.linking
            .invalidate_if_source_changed(self.valid_writing_target());
        // Graph frames, pins, geometry pairing, and camera commits (§W07).
        crate::host::graph::pump(self);
        crate::host::occurrences::pump(self);
        crate::host::file_browser::pump(self);
        crate::host::vault_search::pump(self);
    }

    pub(super) fn admit_link_verdict_queries(&mut self) {
        let Some(flavite) = self.flavite.as_ref() else {
            return;
        };
        let live_tabs = self
            .workspace
            .tabs()
            .map(|(tab, _)| *tab)
            .collect::<BTreeSet<_>>();
        self.link_verdict_requests
            .retain(|tab, _| live_tabs.contains(tab));
        self.link_verdict_sequences
            .retain(|tab, _| live_tabs.contains(tab));
        self.link_verdicts.retain(|tab, _| live_tabs.contains(tab));
        let requests = self
            .workspace
            .tabs()
            .filter_map(|(tab, session)| {
                if !matches!(session.kind(), flavite_workspace::ViewKind::Note(_)) {
                    return None;
                }
                let incarnation = session.interaction().incarnation;
                let view = self.note_editor_view(*tab)?;
                let current = (view.buffer_id, view.revision);
                let previous = self.link_verdict_requests.get(tab).copied();
                if previous.is_some_and(|(old_incarnation, buffer, revision, _)| {
                    old_incarnation == incarnation && (buffer, revision) == current
                }) || self.link_verdicts.get(tab).is_some_and(|snapshot| {
                    snapshot.incarnation == incarnation
                        && (snapshot.buffer_id, snapshot.revision) == current
                }) {
                    return None;
                }
                let sequence = self
                    .link_verdict_sequences
                    .get(tab)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
                let source_path = view
                    .path
                    .strip_prefix(&self.root)
                    .unwrap_or(&view.path)
                    .to_path_buf();
                Some((
                    *tab,
                    incarnation,
                    sequence,
                    view.buffer_id,
                    view.revision,
                    source_path,
                ))
            })
            .collect::<Vec<_>>();
        for (tab, incarnation, sequence, buffer_id, revision, source_path) in requests {
            match flavite.submit_link_verdicts(
                tab.raw(),
                incarnation,
                sequence,
                buffer_id,
                revision,
                source_path,
            ) {
                Ok(_) => {
                    self.link_verdict_requests
                        .insert(tab, (incarnation, buffer_id, revision, sequence));
                    self.link_verdict_sequences.insert(tab, sequence);
                    self.link_verdicts.remove(&tab);
                }
                Err(flavite_api::QuerySubmitError::Busy) => {}
            }
        }
    }

    pub(super) fn observe_link_verdicts(&mut self, outcome: &flavite_api::QueryOutcome) -> bool {
        if outcome.token.purpose != flavite_api::QueryPurpose::LinkVerdicts {
            return false;
        }
        let tab = TabId::from_raw(outcome.token.context_tab);
        let Some((incarnation, buffer_id, revision, sequence)) =
            self.link_verdict_requests.get(&tab).copied()
        else {
            return true;
        };
        if sequence != outcome.token.binding_sequence
            || incarnation != outcome.token.incarnation
            || self.workspace.tab(&tab).is_none_or(|session| {
                session.interaction().incarnation != outcome.token.incarnation
            })
        {
            return true;
        }
        let matches_current = self
            .note_editor_view(tab)
            .is_some_and(|view| view.buffer_id == buffer_id && view.revision == revision);
        if !matches_current {
            self.link_verdict_requests.remove(&tab);
            return true;
        }
        match &outcome.result {
            flavite_api::ContextQueryResult::LinkVerdicts {
                buffer_id: result_buffer,
                revision: result_revision,
                verdicts,
                ..
            } if *result_buffer == buffer_id && *result_revision == revision => {
                let mapped = verdicts
                    .iter()
                    .map(|verdict| {
                        let state = match verdict.state {
                            flavite_api::LinkVerdictState::Resolved => {
                                flavite_editor::LinkResolution::Resolved
                            }
                            flavite_api::LinkVerdictState::Ambiguous => {
                                flavite_editor::LinkResolution::MultipleCandidates
                            }
                            flavite_api::LinkVerdictState::Unresolved => {
                                flavite_editor::LinkResolution::Unresolved
                            }
                            flavite_api::LinkVerdictState::NotApplicable => {
                                flavite_editor::LinkResolution::NotApplicable
                            }
                        };
                        (verdict.target_key.clone(), state)
                    })
                    .collect();
                self.link_verdicts.insert(
                    tab,
                    LinkVerdictSnapshot {
                        incarnation,
                        buffer_id,
                        revision,
                        values: std::sync::Arc::new(mapped),
                    },
                );
            }
            flavite_api::ContextQueryResult::Updating
            | flavite_api::ContextQueryResult::Failed { .. } => {
                self.link_verdict_requests.remove(&tab);
            }
            _ => {
                self.link_verdict_requests.remove(&tab);
            }
        }
        true
    }

    /// Route one completion to its document flight, independent of which
    /// tab still exists (TD-09). Outcomes without a live flight stay typed
    /// in the ledger and are presented with their real result.
    /// Route one terminal completion to its owning surface. Public so the
    /// visual/integration harnesses can drive correlated completions
    /// directly; production callers go through the pump.
    pub fn route_completion(&mut self, completion: flavite_api::OperationCompletion) {
        // W12: a close plan's own save completion drives the close; other
        // routing must not consume it.
        if self.route_close_completion(completion.request_id, &completion.result) {
            return;
        }
        if crate::host::occurrences::completion(self, &completion) {
            return;
        }
        if crate::host::note_search::completion(self, &completion) {
            return;
        }
        if crate::host::selection_search::completion(self, &completion) {
            return;
        }
        if crate::host::command_args::completion(self, &completion) {
            return;
        }
        if self.replace.observe(&completion) {
            return;
        }
        if self.linking.handles(completion.request_id) {
            self.route_link_completion(completion);
            return;
        }
        let success_data = match &completion.result {
            ExecutionResult::Local(LocalResult::Success(success)) => Some(&success.data),
            _ => None,
        };
        let is_create = self.operations.label_of(completion.request_id) == Some("note.create")
            || success_data.is_some_and(|data| {
                data.get("path").is_some()
                    && data.get("buffer_id").is_some()
                    && data.get("hash").is_none()
            });
        let is_rename = self.operations.label_of(completion.request_id) == Some("note.rename")
            || success_data.is_some_and(|data| {
                data.get("txn_id").is_some()
                    && data.get("from").is_some()
                    && data.get("to").is_some()
            });
        if is_create
            && let ExecutionResult::Local(LocalResult::Success(success)) = &completion.result
            && let Some(path) = success.data.get("path").and_then(serde_json::Value::as_str)
            && let Ok(relative) = std::path::Path::new(path).strip_prefix(&self.root)
            && let Ok(locator) = NoteLocator::from_relative(relative)
        {
            self.status = format!("Created {}", locator.components().join("/"));
            self.request_catalog_refresh();
            self.open_intent(crate::host::open_intents::OpenIntent::reuse(locator, None));
            return;
        }
        if is_rename
            && let ExecutionResult::Local(LocalResult::Success(success)) = &completion.result
            && let (Some(from), Some(to)) = (
                success.data.get("from").and_then(serde_json::Value::as_str),
                success.data.get("to").and_then(serde_json::Value::as_str),
            )
            && let (Ok(from_path), Ok(to_path)) = (
                std::path::Path::new(from).strip_prefix(&self.root),
                std::path::Path::new(to).strip_prefix(&self.root),
            )
            && let (Ok(from_locator), Ok(to_locator)) = (
                NoteLocator::from_relative(from_path),
                NoteLocator::from_relative(to_path),
            )
        {
            self.status = format!("Renamed to {}", to_locator.components().join("/"));
            // Every note view, history view, pinned binding, and nav entry
            // follows the renamed identity (T0–T2 authoritative update).
            self.dispatch_layout(|revision| LayoutAction::RelocateNote {
                expected_revision: revision,
                from: from_locator.clone(),
                to: to_locator.clone(),
            });
            self.nav.relocate(&from_locator, &to_locator);
            self.request_catalog_refresh();
            self.refresh_semantics();
            return;
        }
        let flight = self.notes.finish_request(completion.request_id);
        let locator = flight.as_ref().map(|flight| flight.locator.clone());
        let tabs = flight.map(|flight| flight.tabs).unwrap_or_default();
        match &completion.result {
            ExecutionResult::Local(LocalResult::Success(success)) => {
                let buffer = success
                    .data
                    .get("buffer_id")
                    .and_then(serde_json::Value::as_u64);
                if let Some(locator) = &locator {
                    self.notes.install_buffer(locator, buffer);
                }
                // Every lease on the document shares the flight outcome.
                for tab in tabs {
                    self.dispatch_layout(|revision| LayoutAction::NoteLoadReady {
                        expected_revision: revision,
                        tab,
                    });
                }
            }
            _ => {
                // §6.10: a cold open completing with a typed encoding
                // decision records the per-tab pending choice — the
                // synchronous arm in `open_note_tab` cannot see async
                // flight completions.
                let encoding_choice = match &completion.result {
                    ExecutionResult::ActionRequired { code, data, .. }
                        if code == "encoding-choice-required" =>
                    {
                        Some((code.clone(), data.clone()))
                    }
                    _ => None,
                };
                if let Some((code, data)) = encoding_choice {
                    let payload = data
                        .as_ref()
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    let path = locator
                        .as_ref()
                        .map(|loc| loc.to_path(&self.root))
                        .unwrap_or_default();
                    for tab in &tabs {
                        self.encoding
                            .record(*tab, code.clone(), payload.clone(), path.clone());
                    }
                    self.status = "Encoding choice required: pick an explicit format".into();
                } else {
                    // A flight with a locator would otherwise swallow the
                    // reason; the failed note view says "unavailable" but
                    // not why.
                    self.status = crate::operation::describe_completion(&completion);
                }
                for tab in tabs {
                    self.dispatch_layout(|revision| LayoutAction::NoteLoadFailed {
                        expected_revision: revision,
                        tab,
                    });
                }
            }
        }
        if locator.is_none() {
            self.status = crate::operation::describe_completion(&completion);
        }
    }

    /// Route a served `link.prepare` completion: commit immediately by
    /// default, or hold the plan for explicit confirmation (D-05).
    pub(super) fn route_link_completion(&mut self, completion: flavite_api::OperationCompletion) {
        match &completion.result {
            ExecutionResult::Local(LocalResult::Success(success)) => {
                let Some(prepared) = crate::host::linking::prepared_from_data(&success.data) else {
                    self.linking
                        .finish(crate::host::linking::GestureState::Failed {
                            code: "link.prepare_malformed".into(),
                            repair: "prepare the link again".into(),
                        });
                    return;
                };
                let serialized = prepared.serialized_link.clone();
                let display = prepared.target_display.clone();
                match self.linking.observe_prepared(
                    completion.request_id,
                    prepared.plan_id,
                    prepared.serialized_link,
                    prepared.target_display,
                    prepared.requires_confirmation,
                ) {
                    Some((sequence, plan_id)) => {
                        self.commit_link_insert(sequence, plan_id, serialized, display)
                    }
                    None => {
                        self.status =
                            format!("Link plan to {display} is ready — confirm to insert it");
                    }
                }
            }
            ExecutionResult::Local(LocalResult::Error(error)) => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: error.code.clone(),
                        repair: error.message.clone(),
                    });
                self.status = crate::operation::describe_local_error(error);
            }
            other => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: "link.prepare_failed".into(),
                        repair: "prepare the link again".into(),
                    });
                self.status = format!("Link not inserted: {other:?}");
            }
        }
    }

    /// Commit one prepared plan (synchronous guarded edit at the core).
    pub(super) fn commit_link_insert(
        &mut self,
        sequence: u64,
        plan_id: String,
        serialized: String,
        display: String,
    ) {
        let expected = self.workspace.writing_target();
        let replacement_start = self
            .linking
            .pending_source()
            .and_then(|s| s.replacement_start);
        let same_source = self.linking.pending_source().is_some_and(|source| {
            self.valid_writing_target()
                == Some((
                    source.tab,
                    source.incarnation,
                    source.buffer_id,
                    source.revision,
                    source.caret,
                ))
        });
        if !same_source || self.has_composition() {
            self.linking.cancel();
            self.status = "The insertion point changed; place the cursor and try again".into();
            return;
        }
        let Some(flavite) = &self.flavite else {
            self.linking.cancel();
            return;
        };
        let Some(client) = self.linking.client else {
            self.linking.cancel();
            return;
        };
        let Ok(plan_id_value) = plan_id.parse::<u128>() else {
            self.linking
                .finish(crate::host::linking::GestureState::Failed {
                    code: "link.plan_id".into(),
                    repair: "prepare the link again".into(),
                });
            return;
        };
        let request_id = flavite.command_registry().next_request_id();
        let invocation = Invocation::with_preconditions(
            request_id,
            "link.insert",
            serde_json::json!({
                "intent": { "client": client, "sequence": sequence },
                "plan_id": plan_id_value,
            }),
            Origin::Gui,
            flavite_api::Preconditions::new().requires_write(),
        );
        match flavite.execute(invocation) {
            ExecutionResult::Local(LocalResult::Success(success)) => {
                if let Some(target) = expected
                    && let Some(revision) = success.data["revision"].as_u64()
                    && let Some(caret) = replacement_start
                        .unwrap_or(target.caret_text_byte)
                        .checked_add(serialized.len())
                    && let Some(view) = self.note_editor_view(target.tab)
                    && view.revision == revision
                {
                    // The insert landed outside the captured-input chain, so
                    // the acknowledged interaction must be advanced here. It
                    // goes through the full api acknowledgment — the same one
                    // typing and pointer commits use — because that path also
                    // commits the Session's editor-view stamp; a workspace-only
                    // target bump would leave the next ticketed edit (typing,
                    // undo) refused at the stale stamp.
                    let acknowledged = self
                        .workspace
                        .tab(&target.tab)
                        .map(|session| session.interaction().clone())
                        .is_some_and(|mut interaction| {
                            interaction.buffer_id = Some(view.buffer_id);
                            interaction.revision = revision;
                            interaction.sequence = interaction.sequence.saturating_add(1);
                            interaction.selections =
                                vec![flavite_workspace::CommittedSelection::caret(caret)];
                            interaction.primary = 0;
                            interaction.focused = true;
                            self.acknowledge_editor_interaction(
                                interaction,
                                &view.text.materialize(),
                            )
                            .is_ok()
                        });
                    if !acknowledged {
                        self.workspace.invalidate_writing_target(target.buffer_id);
                    }
                }
                self.linking
                    .finish(crate::host::linking::GestureState::Inserted {
                        serialized_link: serialized.clone(),
                        target: display,
                    });
                self.status = format!("Inserted {serialized}");
            }
            ExecutionResult::Local(LocalResult::Error(error)) => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: error.code.clone(),
                        repair: error.message.clone(),
                    });
                self.status = crate::operation::describe_local_error(error);
            }
            ExecutionResult::Rejected(rejected) => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: format!("{:?}", rejected.reason),
                        repair: "prepare the link again".into(),
                    });
                self.status = format!(
                    "Link not inserted: {}",
                    crate::operation::describe_rejection(&rejected.reason)
                );
            }
            other => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: "link.insert_unexpected".into(),
                        repair: "prepare the link again".into(),
                    });
                self.status = format!("Link not inserted: {other:?}");
            }
        }
    }
}
