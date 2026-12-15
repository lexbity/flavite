use super::*;

impl Session {
    /// The current version of `graph_buffer_stamp()` output (RFC-0005
    /// S5). Monotonic within this process; the graph service compares it
    /// across wakes to skip database work when nothing changed (FR-3).
    #[must_use]
    pub fn buffer_stamp_version(&self) -> u64 {
        self.buffer_stamp_version.load(Ordering::Acquire)
    }

    /// The app-wide retained-history byte ceiling across open buffers.
    #[must_use]
    pub fn app_history_budget(&self) -> u64 {
        self.app_history_budget.load(Ordering::Acquire)
    }

    /// Replace the app-wide retained-history byte ceiling (tests, tuning).
    pub fn set_app_history_budget(&self, bytes: u64) {
        self.app_history_budget.store(bytes, Ordering::Release);
    }

    /// Replace the per-buffer retained-history budgets of every open buffer
    /// and of every buffer opened afterwards (test/harness tuning; the
    /// manager default persists for the process — FEUX-0002 X01: the
    /// harness shrinks budgets at startup, before any note opens).
    pub fn set_buffer_history_budgets(&self, bytes: u64, nodes: u64) {
        let budget = flavite_buffer::budget::Budget {
            max_bytes: bytes,
            max_nodes: nodes,
        };
        let mut manager = self.buffer_manager.lock_recovering();
        manager.set_default_history_budget(budget);
    }

    /// Record one stamp-relevant buffer transition: bump the version
    /// atomic and, when a signal is wired, publish it (lossy; RFC-0005
    /// S6). Callers are all buffer-mutation sites in this module.
    pub(super) fn note_buffer_transition(&self) {
        self.buffer_stamp_version.fetch_add(1, Ordering::Release);
        if let Some(signal) = &self.buffer_signal {
            signal.notify();
        }
    }

    /// Generate a new request ID.
    pub(super) fn next_request_id(&self) -> u64 {
        self.request_counter.fetch_add(1, Ordering::SeqCst)
    }

    /// Acquire the buffer-manager lock, timing the wait into the thread-local
    /// accumulator emitted on the `edit.lock_wait` span by [`Session::execute`]
    /// (RFC-0011 S7 instrumentation — no behavioral change).
    pub(super) fn lock_buffer_manager(&self) -> std::sync::MutexGuard<'_, BufferManager> {
        let started = std::time::Instant::now();
        let guard = self.buffer_manager.lock_recovering();
        BUFFER_MANAGER_WAIT_US.with(|cell| cell.set(cell.get() + started.elapsed().as_micros()));
        guard
    }

    /// Execute a command.
    ///
    /// The turn body runs inside an unwinding-catch boundary: a panic in a
    /// command
    /// transition is contained at this boundary, logged, counted in
    /// `Session::panics_total`, and surfaced as
    /// [`SessionEvent::Panicked`]; the caller receives an honest
    /// [`SessionResult::Error`] naming the panic instead of an unwinding
    /// host. The Session stays operable (locks recover per `sync.rs`;
    /// collections are memory-safe after unwind) — the host decides
    /// whether to continue or restart.
    pub fn execute(&self, command: SessionCommand) -> SessionResult {
        // RFC-0008 S1 (FR-10): the keystroke turn's `driving_turn` acquire.
        // The span covers the lock wait and records its duration into the
        // `wait_us` field when the span closes; `buffer_manager_wait`
        // accumulates the buffer-manager lock waits of the turn body
        // (RFC-0011 S7).
        let lock_started = std::time::Instant::now();
        let lock_wait = tracing::info_span!(
            "edit.lock_wait",
            wait_us = tracing::field::Empty,
            buffer_manager_wait = tracing::field::Empty
        );
        let _turn = lock_wait.in_scope(|| self.driving_turn.lock_recovering());
        lock_wait.record("wait_us", lock_started.elapsed().as_micros());
        let activation = match &command {
            SessionCommand::ApplyEdits {
                buffer_id,
                revision,
                operation,
                ..
            }
            | SessionCommand::Undo {
                buffer_id,
                revision,
                operation,
            }
            | SessionCommand::Redo {
                buffer_id,
                revision,
                operation,
            }
            | SessionCommand::RestoreEditingState {
                buffer_id,
                revision,
                operation,
                ..
            } => Some((*buffer_id, *revision, *operation)),
            _ => None,
        };
        let transition_source = activation
            .map(|(buffer, revision, _)| (buffer, revision))
            .or(match &command {
                SessionCommand::RestoreHistory {
                    buffer_id,
                    revision,
                    ..
                } => Some((*buffer_id, *revision)),
                _ => None,
            });
        if let Some((buffer, revision, op)) = activation {
            if let Some(replay) = self.replay_editor_operation(&op) {
                return replay;
            }
            if op.buffer_id == buffer.as_u64() && op.revision != revision.as_u64() {
                let result = SessionResult::StaleRevision {
                    buffer_id: buffer,
                    expected: revision,
                    actual: Revision::new(op.revision),
                };
                self.editor_operations
                    .lock_recovering()
                    .record_receipt(&op, &result);
                return result;
            }
            let origin_mismatch = op.view.is_some_and(|stamp|match &command {
                SessionCommand::ApplyEdits {editor,undo_policy,..} => editor.as_ref().is_some_and(|record|record.origin!=format!("{:032x}",stamp.view)) || matches!(undo_policy,flavite_buffer::undo::UndoPolicy::Context {origin} if *origin!=stamp.view),
                _=>false,
            });
            let refusal = if op.buffer_id != buffer.as_u64() || origin_mismatch {
                Some("UnknownOperation")
            } else if op.revision != revision.as_u64() {
                Some("StaleRevision")
            } else if op.view.is_some_and(|stamp| {
                self.editor_views.lock_recovering().get(&stamp.view)
                    != Some(&(buffer, revision, stamp))
            }) {
                Some("StaleSelectionVersion")
            } else {
                None
            };
            if let Some(message) = refusal {
                let result = SessionResult::Error {
                    message: message.into(),
                };
                self.editor_operations
                    .lock_recovering()
                    .record_receipt(&op, &result);
                return result;
            }
        }
        BUFFER_MANAGER_WAIT_US.with(|cell| cell.set(0));
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.execute_turn(command)
        })) {
            Ok(result) => result,
            Err(payload) => self.record_contained_panic(&payload, "execute"),
        };
        if let (Some((buffer, before)), SessionResult::Success(success)) =
            (transition_source, &result)
        {
            let transition = match success {
                CommandResult::EditsApplied {
                    new_revision,
                    movement,
                    ..
                }
                | CommandResult::UndoPerformed {
                    new_revision,
                    movement,
                    ..
                }
                | CommandResult::RedoPerformed {
                    new_revision,
                    movement,
                    ..
                } => movement.as_ref().map(|movement| (*new_revision, movement)),
                CommandResult::EditingStateRestored {
                    revision, movement, ..
                } => Some((*revision, movement)),
                CommandResult::HistoryRestored {
                    new_revision,
                    movement,
                    ..
                } => Some((*new_revision, movement)),
                _ => None,
            };
            if let Some((after, movement)) = transition
                && after != before
            {
                // Keep only one bounded delta per live buffer, with no view
                // selections or source bytes. Missing intermediate transitions
                // explicitly require host resynchronization.
                self.editor_movements.lock_recovering().insert(
                    buffer,
                    (
                        before,
                        after,
                        flavite_buffer::history::HistoryMovement {
                            spans: movement.spans.clone(),
                            step_ends: movement.step_ends.clone(),
                            truncated: movement.truncated,
                            selections: None,
                            primary: None,
                        },
                    ),
                );
            }
        }
        if let Some((_, _, op)) = activation {
            self.editor_operations
                .lock_recovering()
                .record_receipt(&op, &result);
        }
        // RFC-0011 S7: emit the accumulated buffer-manager lock wait of the
        // turn body onto the lock-wait span (instrumentation only).
        lock_wait.record(
            "buffer_manager_wait",
            BUFFER_MANAGER_WAIT_US.with(|cell| cell.get()),
        );
        result
    }

    pub fn editor_movement(
        &self,
        buffer: BufferId,
        before: Revision,
        after: Revision,
    ) -> Option<flavite_buffer::history::HistoryMovement> {
        let movements = self.editor_movements.lock_recovering();
        let (from, to, movement) = movements.get(&buffer)?;
        (*from == before && *to == after).then(|| movement.clone())
    }

    /// Pending operations have no replay. All terminal paths return their
    /// original receipt or a typed cancellation/expiry refusal.
    pub fn replay_editor_operation(
        &self,
        op: &crate::editor_receipts::OperationId,
    ) -> Option<SessionResult> {
        let ledger = self.editor_operations.lock_recovering();
        if let Some(receipt) = ledger.receipt(op) {
            return Some(receipt);
        }
        use crate::editor_receipts::TicketStatus;
        let message = match ledger.admit(op) {
            TicketStatus::Pending => return None,
            TicketStatus::AlreadyApplied => "AlreadyApplied",
            TicketStatus::Cancelled => "Cancelled",
            TicketStatus::Retired => "ReceiptExpired",
            TicketStatus::Unknown => "UnknownOperation",
        };
        Some(SessionResult::Error {
            message: message.into(),
        })
    }

    pub(super) fn execute_turn(&self, command: SessionCommand) -> SessionResult {
        self.pump_external_changes_inner();
        let edited_path = match &command {
            SessionCommand::EditStructure { buffer_id, .. }
            | SessionCommand::ApplyEdits { buffer_id, .. }
            | SessionCommand::RestoreEditingState { buffer_id, .. }
            | SessionCommand::Undo { buffer_id, .. }
            | SessionCommand::Redo { buffer_id, .. } => {
                self.lock_buffer_manager().path_for_id(*buffer_id).cloned()
            }
            SessionCommand::LinkInsert { intent, plan_id }
            | SessionCommand::LinkRemove { intent, plan_id } => {
                let source = self
                    .link_plans
                    .lock_recovering()
                    .source_for(*intent, *plan_id);
                source.and_then(|id| {
                    self.buffer_manager
                        .lock_recovering()
                        .path_for_id(id.into())
                        .cloned()
                })
            }
            SessionCommand::ApplyMerge { path, .. }
            | SessionCommand::ResolveConflict { path, .. }
            | SessionCommand::RestoreRecovery { path }
            | SessionCommand::RestoreHistory { path, .. } => Some(path.clone()),
            _ => None,
        };
        let result = self.execute_inner(command);
        if let Some(path) = edited_path
            && matches!(
                &result,
                SessionResult::Success(_) | SessionResult::Pending { .. }
            )
        {
            self.last_edit
                .lock_recovering()
                .insert(path.clone(), std::time::Instant::now());
            self.autosave_attempted.lock_recovering().remove(&path);
        }
        result
    }

    /// Apply queued disk observations on the host pump. GUI hosts call this
    /// from their regular timer; command execution also drains before running.
    ///
    /// Like [`Session::execute`], the whole turn is panic-contained: a panic
    /// in any pump helper is recorded (log + counter +
    /// [`SessionEvent::Panicked`]) and the turn is released. The pump has no
    /// result to fail, so the event is the signal.
    pub fn pump(&self) {
        let _turn = self.driving_turn.lock_recovering();
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.pump_turn()))
        {
            // The pump has no result to fail: the recorded event is the
            // signal and the turn is released when this frame returns.
            self.record_contained_panic(&payload, "pump");
        }
    }

    pub(super) fn pump_turn(&self) {
        self.pump_external_changes_inner();
        self.pump_recovery_notices();
        self.pump_structure_completions();
        self.pump_link_completions();
        self.pump_text_completions();
        self.pump_replace_completions();
        self.pump_open_completions();
        self.pump_save_completions();
        self.pump_reconcile_completions();
        self.pump_rename_completions();
        self.pump_autosave();
        // Recovery checkpoints run on the dedicated worker created with the
        // Session. Never perform recovery filesystem or actor I/O while this
        // host pump owns the Session driving-turn lock.
    }

    /// Shared containment core called by both turn wrappers.
    ///
    /// Behaviour proven by tests (the six-line catch plumbing in the two
    /// turn wrappers is reviewed by eye): (a) logs at error level, (b) increments
    /// [`Session::panics_total`], (c) emits [`SessionEvent::Panicked`]
    /// through the event channel, (d) returns the honest error result
    /// naming the panic for `execute` (the pump wrapper discards it — the
    /// event is its signal). Never re-panics, never aborts.
    pub(super) fn record_contained_panic(
        &self,
        payload: &(dyn std::any::Any + Send),
        turn: &'static str,
    ) -> SessionResult {
        let message = panic_message(payload);
        tracing::error!(
            target: "vault::session",
            turn,
            panic = %message,
            "session turn panicked",
        );
        // SeqCst: this counter is the operator's ground truth and is read
        // cross-thread.
        let panics_total = self.panics_total.fetch_add(1, Ordering::SeqCst) + 1;
        self.session_events
            .lock_recovering()
            .push_back(SessionEvent::Panicked {
                message: message.clone(),
                panics_total,
            });
        SessionResult::Error {
            message: format!("session turn panicked during {turn}: {message}"),
        }
    }

    pub(crate) fn structure_completions_full(&self) -> bool {
        self.completions.lock_recovering().len() >= MAX_PENDING_SAVE_OPERATIONS - 64
    }
    pub(crate) fn next_structure_request(&self) -> u64 {
        self.next_request_id()
    }
    pub(super) fn pump_structure_completions(&self) {
        while let Ok(prepared) = self.structure_worker.results.try_recv() {
            let result = match prepared.patch {
                Ok(op) => self.apply_structure_patch(prepared.buffer, prepared.revision, op),
                Err(message) => SessionResult::ActionRequired {
                    code: "structure.source",
                    data: Some(message),
                },
            };
            if matches!(result, SessionResult::Success(_))
                && let Some(path) = self
                    .buffer_manager
                    .lock_recovering()
                    .path_for_id(prepared.buffer)
                    .cloned()
            {
                self.last_edit
                    .lock_recovering()
                    .insert(path.clone(), std::time::Instant::now());
                self.autosave_attempted.lock_recovering().remove(&path);
            }
            self.record_completion(prepared.request, result);
            self.structure_worker.retired();
        }
    }

    pub(super) fn pump_link_completions(&self) {
        while let Ok(message) = self.link_results.try_recv() {
            self.record_completion(message.request_id, message.result);
        }
    }

    pub(super) fn pump_recovery_notices(&self) {
        let codes = self
            .recovery_notices
            .lock_recovering()
            .drain(..)
            .collect::<Vec<_>>();
        for code in codes {
            self.notice
                .send(crate::channels::Notice::ActionRequired { code, note: None });
        }
    }

    pub(super) fn pump_autosave(&self) {
        let Some(jobs) = &self.autosave_jobs else {
            return;
        };
        // 1. Drain completed off-turn serializations first: admit them to
        //    the actor exactly as a synchronous autosave would be, before
        //    staging this tick's captures (so flight admission is visible
        //    to the per-buffer in-flight guard below).
        while let Ok(work) = self.autosave_results.try_recv() {
            self.finish_autosave_work(work);
        }
        // 2. Stage due buffers under the turn. The capture is O(1) (Arc
        //    clones); the full materialization/serialization runs on the
        //    autosave worker (RFC-0011 S7 — the UI pump never encodes).
        let now = std::time::Instant::now();
        let dirty = self
            .buffer_manager
            .lock_recovering()
            .dirty_buffers()
            .into_iter()
            .filter(|(_, buffer)| buffer.allows_autosave())
            // S09/D-11: a draft replacement holds the source lease through
            // its durable checkpoint; autosave must not save the
            // after-text mid-effect. The lease refuses it anyway; skipping
            // avoids noisy failure records for a normal policy pause.
            .filter(|(path, _)| !self.leased_by_replace(path))
            .map(|(path, buffer)| (path.clone(), buffer.buffer_id(), buffer.revision()))
            .collect::<Vec<_>>();
        for (path, buffer_id, revision) in dirty {
            let last_edit = {
                let mut deadlines = self.last_edit.lock_recovering();
                *deadlines.entry(path.clone()).or_insert(now)
            };
            if now.duration_since(last_edit) < self.autosave_idle_interval
                || self.autosave_attempted.lock_recovering().get(&path) == Some(&revision)
                || self
                    .save_flights
                    .lock_recovering()
                    .contains_key(&buffer_id.as_u64())
            {
                continue;
            }
            let staged = {
                let key = native_note_key(&path, &self.identity.root);
                let absent = self.absent_on_open.lock_recovering().contains(&path);
                let mut manager = self.buffer_manager.lock_recovering();
                let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
                    continue;
                };
                // Keep the same boundary discipline as a synchronous save:
                // seal the undo group before the durable snapshot is staged.
                buffer.model_mut().seal_undo_group();
                let precondition = if absent {
                    DiskPrecondition::Absent
                } else if let Some(hash) = buffer.base_hash() {
                    DiskPrecondition::Existing(hash.as_bytes())
                } else {
                    // No disk base; explicit create resolution is required
                    // (the same refusal as save_note). Leave the revision
                    // unmarked so a later state change can retry.
                    continue;
                };
                crate::autosave::StagedAutosave {
                    request_id: self.next_request_id(),
                    path: path.clone(),
                    note_key: key,
                    buffer_id: buffer_id.as_u64(),
                    revision: revision.as_u64(),
                    version: Arc::clone(buffer.model().version_state()),
                    base_hash: buffer.base_hash(),
                    merge_base: buffer.base_bytes_shared(),
                    precondition,
                }
            };
            // Backpressure: if the worker is backlogged, skip this tick
            // WITHOUT marking the revision attempted, so the next pump
            // retries once the queue drains.
            if jobs.try_send(staged).is_err() {
                continue;
            }
            self.autosave_attempted
                .lock_recovering()
                .insert(path.clone(), revision);
        }
    }

    /// Admit a completed off-turn autosave serialization: persist the
    /// format-binding intent when needed, submit the request to the actor,
    /// and record/notice failures. Runs on the host pump (single writer to
    /// session state); all heavy work happened on the worker.
    pub(super) fn finish_autosave_work(&self, work: crate::autosave::AutosaveWork) {
        match work {
            crate::autosave::AutosaveWork::EncodeRefused { path, code, data } => {
                // Surface the same typed actionable error a synchronous save
                // would (strict-ASCII draft / output-limit refusal).
                self.notice.send(crate::channels::Notice::ActionRequired {
                    code,
                    note: Some(flavite_buffer::manager::NoteRef::new(path.clone())),
                });
                let failure = SessionResult::ActionRequired { code, data };
                self.record_autosave_failure(&path, &failure);
            }
            crate::autosave::AutosaveWork::Panicked { path } => {
                tracing::error!(path = %path.display(), "autosave serialization panicked on the worker");
                let failure = SessionResult::Error {
                    message: "autosave serialization panicked on the worker".into(),
                };
                self.record_autosave_failure(&path, &failure);
            }
            crate::autosave::AutosaveWork::Ready {
                request,
                needs_hint,
                leading_signature,
                nul_content,
                base_hash,
                source_format,
            } => {
                if needs_hint {
                    let hex_key = hex::encode(&request.note_key);
                    let intent = crate::encoding::BindingIntent {
                        native_key: hex_key.clone(),
                        old_raw_hash: base_hash.map(|hash| hash.as_bytes()).unwrap_or([0u8; 32]),
                        output_raw_hash: *blake3::hash(&request.bytes).as_bytes(),
                        encoding: source_format.encoding(),
                        bom: source_format.bom(),
                        preserve_leading_signature: leading_signature && !source_format.bom(),
                        nul_content_confirmed: nul_content,
                    };
                    if let Err(error) = self.encoding_hints.update(|record| {
                        record.intents.insert(hex_key, intent);
                    }) {
                        tracing::warn!(path = %request.path.display(), ?error, "format-binding intent refused");
                        self.record_autosave_failure(
                            &request.path,
                            &SessionResult::ActionRequired {
                                code: crate::encoding::HINT_UNAVAILABLE_CODE,
                                data: None,
                            },
                        );
                        return;
                    }
                }
                // Track the admitted request so a completion failure is
                // counted as an autosave failure (pump_save_completions).
                // Inserted only after a successful submit — a request that
                // never reached the actor leaves no set entry behind.
                match self.actor.submit_save(request.clone()) {
                    Ok(response) => {
                        self.autosave_requests
                            .lock_recovering()
                            .insert(request.request_id);
                        self.save_flights.lock_recovering().insert(
                            request.buffer_id,
                            SaveFlight {
                                request,
                                response,
                                queued: None,
                            },
                        );
                    }
                    Err(error) => {
                        self.record_autosave_failure(
                            &request.path,
                            &SessionResult::Error {
                                message: error.to_string(),
                            },
                        );
                    }
                }
            }
        }
    }

    pub(super) fn record_autosave_failure(&self, path: &Path, result: &SessionResult) {
        self.autosave_failures_total.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(path = %path.display(), result = ?result, "autosave failed");
        if let Err(error) = self.actor.record_autosave_failure() {
            tracing::error!(path = %path.display(), %error, "failed to persist autosave counter");
        }
    }

    pub(super) fn pump_external_changes_inner(&self) {
        self.pump_buffer_patch_requests();
        while let Ok(event) = self.actor_events.try_recv() {
            match event {
                crate::actor::VaultActorEvent::ExternalChange { path, bytes } => {
                    self.session_events.lock_recovering().push_back(
                        SessionEvent::ExternalChangeDetected {
                            path: path.clone(),
                            deleted: false,
                        },
                    );
                    let mut manager = self.buffer_manager.lock_recovering();
                    // External bytes are strictly decoded under Auto: an
                    // unambiguous new format may be adopted only while the
                    // buffer is clean, and a stale hint never reinterprets
                    // them silently (§6.10). A decode failure leaves the
                    // existing text intact and requests an explicit choice.
                    let decoded = if manager.get_buffer(&path).is_some_and(|buffer| {
                        buffer.state() == flavite_buffer::state::BufferState::Orphaned
                    }) {
                        manager.notify_file_recreated(&path, &bytes, DecodePolicy::Auto)
                    } else {
                        manager.notify_external_change(&path, &bytes, DecodePolicy::Auto)
                    };
                    if decoded.is_err() {
                        self.notice.send(crate::channels::Notice::ActionRequired {
                            code: CHOICE_REQUIRED_CODE,
                            note: Some(flavite_buffer::manager::NoteRef::new(path.clone())),
                        });
                    }
                    // RFC-0011 D-11: an external transition publishes the new
                    // root (hint `None` — the source was not this session's
                    // edit).
                    if let Some(buffer) = manager.get_buffer(&path) {
                        self.publish_shared_text(buffer, None);
                    }
                    self.note_buffer_transition();
                    if manager.get_buffer(&path).is_some_and(|buffer| {
                        buffer.state() == flavite_buffer::state::BufferState::Conflicted
                    }) {
                        self.notice.send(crate::channels::Notice::Conflict {
                            note: flavite_buffer::manager::NoteRef::new(path.clone()),
                        });
                    }
                    let _ = self.pulse.send(crate::channels::Pulse::Invalidate {
                        note: flavite_buffer::manager::NoteRef::new(path),
                    });
                }
                crate::actor::VaultActorEvent::Deleted { path } => {
                    self.session_events.lock_recovering().push_back(
                        SessionEvent::ExternalChangeDetected {
                            path: path.clone(),
                            deleted: true,
                        },
                    );
                    let mut manager = self.buffer_manager.lock_recovering();
                    if !manager.notify_file_deleted(&path).is_empty() {
                        self.note_buffer_transition();
                        self.notice.send(crate::channels::Notice::ActionRequired {
                            code: "external_delete",
                            note: Some(flavite_buffer::manager::NoteRef::new(path)),
                        });
                    }
                }
                crate::actor::VaultActorEvent::Renamed { from, to, .. } => {
                    let mut manager = self.buffer_manager.lock_recovering();
                    if manager.rename_buffer(&from, to.clone()) {
                        drop(manager);
                        {
                            let mut last_edit = self.last_edit.lock_recovering();
                            if let Some(edit_time) = last_edit.remove(&from) {
                                last_edit.insert(to.clone(), edit_time);
                            }
                        }
                        {
                            let mut attempted = self.autosave_attempted.lock_recovering();
                            if let Some(revision) = attempted.remove(&from) {
                                attempted.insert(to.clone(), revision);
                            }
                        }
                        {
                            let mut absent = self.absent_on_open.lock_recovering();
                            if absent.remove(&from) {
                                absent.insert(to.clone());
                            }
                        }
                        let _ = self.pulse.send(crate::channels::Pulse::Invalidate {
                            note: flavite_buffer::manager::NoteRef::new(to),
                        });
                    }
                }
                crate::actor::VaultActorEvent::WatcherLost => {
                    self.notice.send(crate::channels::Notice::ActionRequired {
                        code: "watcher_lost",
                        note: None,
                    });
                }
                crate::actor::VaultActorEvent::RenameSuggested {
                    from,
                    to,
                    tier,
                    inbound,
                } => {
                    self.notice.send(crate::channels::Notice::RenameSuggested {
                        from,
                        to,
                        tier,
                        inbound,
                    });
                }
                crate::actor::VaultActorEvent::LinksBroken { from, count } => {
                    self.notice
                        .send(crate::channels::Notice::LinksBroken { from, count });
                }
            }
        }
        self.pump_buffer_patch_requests();
    }

    pub(super) fn pump_buffer_patch_requests(&self) {
        while let Ok(request) = self.actor_buffer_patches.try_recv() {
            let key = (request.txn_id.clone(), request.item_id);
            let buffer_id = BufferId::from(request.buffer_id);
            // One lock on the memoized path (the former code took three).
            let memoized = self
                .journal_memos
                .lock_recovering()
                .entry(buffer_id)
                .or_default()
                .applied
                .get(&key)
                .cloned();
            let result = match memoized {
                // FR-2: replay the recorded outcome without re-applying.
                Some(result) => result,
                None => {
                    let result = self.apply_buffer_patch(&request);
                    self.memo_insert(buffer_id, key, result.clone());
                    result
                }
            };
            let _ = request.reply.send(result);
        }
    }

    /// Record a patch outcome into the buffer's memo, FIFO-evicting at
    /// `JOURNAL_MEMO_CAP` (C1).
    pub(super) fn memo_insert(
        &self,
        buffer_id: BufferId,
        key: (String, u64),
        result: Result<u64, String>,
    ) {
        self.journal_memos
            .lock_recovering()
            .entry(buffer_id)
            .or_default()
            .memoize_applied(key, result);
    }

    /// Record an undo-driven journal cancel into the buffer's memo; redo
    /// consults the same per-buffer scope.
    pub(super) fn memo_cancel(&self, buffer_id: BufferId, key: (String, u64)) {
        self.journal_memos
            .lock_recovering()
            .entry(buffer_id)
            .or_default()
            .memoize_cancelled(key);
    }

    pub(super) fn apply_buffer_patch(
        &self,
        request: &crate::actor::ApplyBufferPatchRequest,
    ) -> Result<u64, String> {
        let buffer_id = BufferId::from(request.buffer_id);
        let mut manager = self.buffer_manager.lock_recovering();
        if manager
            .get_buffer_by_id(buffer_id)
            .is_some_and(|buffer| buffer.state() == flavite_buffer::state::BufferState::Conflicted)
        {
            if let Some(path) = manager.path_for_id(buffer_id).cloned() {
                self.notice.send(crate::channels::Notice::Conflict {
                    note: flavite_buffer::manager::NoteRef::new(path),
                });
            }
            return Err("conflicted".into());
        }
        let buffer = manager
            .get_buffer_by_id_mut(buffer_id)
            .ok_or("buffer is not open")?;
        if buffer.revision().as_u64() != request.expected_revision {
            return Err("StaleRevision".into());
        }
        if *blake3::hash(buffer.base_bytes()).as_bytes() != request.indexed_hash {
            return Err("StaleRevision: indexed base changed".into());
        }
        if request.kind == crate::journal::TransactionItemKind::Alias {
            let snapshot = flavite_syntax::text::TextSnapshot::new(&request.new_base_bytes)
                .map_err(|error| error.to_string())?;
            let revision = buffer.model_mut().apply_journal_snapshot_boundary(
                snapshot,
                flavite_buffer::undo::JournalTag {
                    txn_id: request.txn_id.clone(),
                    item_id: request.item_id,
                },
            );
            buffer.set_base_snapshot(request.new_base_bytes.clone());
            // O(1) root publication (RFC-0011 D-11); the recovery file is
            // materialized off the manager lock from the staged capture.
            let staged = StagedRecovery::from_buffer(buffer);
            self.publish_shared_text(buffer, None);
            drop(manager);
            let recovery = flavite_buffer::recovery::RecoveryFile::from_staged(staged, 0, false);
            self.persist_journal_recovery_snapshot(request, recovery)?;
            return Ok(revision.as_u64());
        }
        let edits = located_patch(
            buffer.text(),
            &request.target_key,
            &request.old_stem,
            &request.new_stem,
        )?;
        if edits.is_empty() {
            return Err("link-absent".into());
        }
        let revision = buffer.model_mut().apply_journal_edit_ops(
            &edits,
            flavite_buffer::undo::JournalTag {
                txn_id: request.txn_id.clone(),
                item_id: request.item_id,
            },
        );
        if revision.as_u64() == request.expected_revision {
            return Err("journal patch failed validation".into());
        }
        buffer.set_base_snapshot(request.new_base_bytes.clone());
        let staged = StagedRecovery::from_buffer(buffer);
        self.publish_shared_text(buffer, None);
        drop(manager);
        let recovery = flavite_buffer::recovery::RecoveryFile::from_staged(staged, 0, false);
        self.persist_journal_recovery_snapshot(request, recovery)?;
        Ok(revision.as_u64())
    }

    pub(super) fn persist_journal_recovery_snapshot(
        &self,
        request: &crate::actor::ApplyBufferPatchRequest,
        recovery: flavite_buffer::recovery::RecoveryFile,
    ) -> Result<(), String> {
        let key = request
            .recovery_key
            .as_deref()
            .ok_or("journal buffer item has no recovery key")?;
        let Some(writer) = self.recovery_writer.as_ref() else {
            // No OS-addressable recovery dir (virtual/unwritable vault):
            // the buffer patch still proceeds; the durable base snapshot is
            // best-effort in that environment.
            return Ok(());
        };
        writer
            .lock()
            .map_err(|_| "recovery writer lock poisoned")?
            .write_snapshot_now(key, recovery)
            .ok_or_else(|| "could not persist journal buffer recovery snapshot".to_owned())?;
        Ok(())
    }

    pub(super) fn execute_inner(&self, command: SessionCommand) -> SessionResult {
        match command {
            SessionCommand::EditStructure {
                buffer_id,
                revision,
                edit,
            } => self.edit_structure(buffer_id, revision, edit),
            SessionCommand::OpenNote { path, policy } => self.open_note(path, policy),
            SessionCommand::CreateNote { path } => self.create_note(path),
            SessionCommand::CloseNote {
                path,
                retain_recovery,
            } => self.close_note(path, retain_recovery),
            SessionCommand::ApplyEdits {
                buffer_id,
                revision,
                ops,
                undo_policy,
                editor,
                operation: _,
                unit,
            } => self.apply_edits(buffer_id, revision, ops, undo_policy, editor, unit),
            SessionCommand::EditingHistory {
                buffer_id,
                revision,
                cursor,
                limit,
            } => self.editing_history(buffer_id, revision, cursor, limit),
            SessionCommand::RestoreEditingState {
                buffer_id,
                revision,
                target,
                operation: _,
            } => self.restore_editing_state(buffer_id, revision, target),
            SessionCommand::ApplyMerge {
                path,
                buffer_id,
                revision,
                disk_hash,
                merged_bytes,
            } => self.apply_merge(path, buffer_id, revision, disk_hash, merged_bytes),
            SessionCommand::SaveNote { path } => self.save_note(path),
            SessionCommand::Reconcile { scope, mode } => self.reconcile(scope, mode),
            SessionCommand::RenameNote { from, to, strategy } => {
                self.rename_note(from, to, strategy.unwrap_or(self.rename_strategy))
            }
            SessionCommand::Undo {
                buffer_id,
                revision,
                operation: _,
            } => self.undo(buffer_id, revision),
            SessionCommand::Redo {
                buffer_id,
                revision,
                operation: _,
            } => self.redo(buffer_id, revision),
            SessionCommand::ResolveConflict { path, resolution } => {
                self.resolve_conflict(path, resolution)
            }
            SessionCommand::RestoreRecovery { path } => self.restore_recovery(path),
            SessionCommand::ReopenEncoding {
                path,
                expected_raw_hash,
                encoding,
                bom,
            } => self.reopen_encoding(path, expected_raw_hash, encoding, bom),
            SessionCommand::ConvertEncoding {
                buffer_id,
                revision,
                target,
            } => self.convert_encoding(buffer_id, revision, target),
            SessionCommand::PrepareReplace {
                request_id,
                request,
            } => self.prepare_replace(request_id, request),
            SessionCommand::FindMatches {
                request_id,
                request,
            } => self.text_find(request_id, request),
            SessionCommand::ReplacePlan {
                request_id,
                request,
            } => self.text_replace_plan(request_id, request),
            SessionCommand::SelectMatches {
                request_id,
                request,
            } => self.text_select_matches(request_id, request),
            SessionCommand::KeepMatching {
                request_id,
                request,
            } => self.text_keep_matching(request_id, request),
            SessionCommand::TextCancel { request_id } => self.text_cancel(request_id),
            SessionCommand::ApplyReplace {
                buffer_id,
                revision,
                plan_id,
            } => self.apply_replace(buffer_id, revision, plan_id),
            SessionCommand::SourceFindStart {
                request_id,
                request,
            } => self.source_find_start(request_id, request),
            SessionCommand::SourceFindPage {
                finder_id,
                note_index,
                match_offset,
                page_len,
            } => self.source_find_page(finder_id, note_index, match_offset, page_len),
            SessionCommand::SourceFindClose { finder_id } => self.source_find_close(finder_id),
            SessionCommand::ReplacePreviewPrepare {
                request_id,
                request,
            } => self.replace_preview_prepare(request_id, request),
            SessionCommand::ReplaceSelect {
                preview_id,
                selected,
            } => self.replace_select(preview_id, selected),
            SessionCommand::ReplaceStatus { preview_id } => self.replace_status(preview_id),
            SessionCommand::ReplacePreviewClose { preview_id } => {
                self.replace_preview_close(preview_id)
            }
            SessionCommand::ReplaceApply {
                request_id,
                preview_id,
                selection_revision,
                idempotency_key,
            } => self.replace_apply(request_id, preview_id, selection_revision, idempotency_key),
            SessionCommand::ReplaceCancel { job_id } => self.replace_cancel(job_id),
            SessionCommand::ReplaceResume {
                request_id,
                job_id,
                idempotency_key,
            } => self.replace_resume(request_id, job_id, idempotency_key),
            SessionCommand::ReplaceRevert {
                request_id,
                job_id,
                idempotency_key,
            } => self.replace_revert(request_id, job_id, idempotency_key),
            SessionCommand::ReplaceJobStatus { job_id } => self.replace_job_status(job_id),
            SessionCommand::RestoreHistory {
                path,
                buffer_id,
                revision,
                hash,
            } => self.restore_history(path, buffer_id, revision, hash),
            SessionCommand::DiscardRecovery { path } => self.discard_recovery(path),
            SessionCommand::FlushRecovery { path } => match self.flush_recovery_note(&path) {
                Ok(receipt) => SessionResult::Success(receipt),
                Err(message) => SessionResult::Error { message },
            },
            SessionCommand::DiscardEdits { path } => self.discard_edits(path),
            SessionCommand::LinkPrepare {
                request,
                request_id,
            } => self.prepare_link(request, request_id),
            SessionCommand::LinkRemove { intent, plan_id } => {
                self.commit_link(intent, plan_id, true)
            }
            SessionCommand::LinkInsert { intent, plan_id } => {
                self.commit_link(intent, plan_id, false)
            }
        }
    }
}
