use super::*;

impl Session {
    /// Admit one replacement preparation (D-05/D-06): validate the
    /// buffer/revision, reserve a plan slot, and dispatch the immutable
    /// snapshot to a bounded prepare worker. Empty queries are Idle, not a
    /// match-everywhere plan.
    pub(super) fn prepare_replace(
        &self,
        request_id: u64,
        request: crate::text_edit::ReplaceRequest,
    ) -> SessionResult {
        self.sweep_text_plans();
        if self.text_plans_full() {
            return SessionResult::Busy;
        }
        let buffer_id = request.buffer_id;
        let text = match self.snapshot_for_revision(buffer_id, request.revision) {
            Ok(text) => text.materialize(),
            Err(result) => return result,
        };
        if self.text_queue_full() {
            return SessionResult::Busy;
        }
        match &self.text_jobs {
            Some(jobs)
                if jobs
                    .send(TextJob {
                        request_id,
                        text,
                        work: TextWork::Prepare(request),
                        cancelled: Arc::new(AtomicBool::new(false)),
                    })
                    .is_ok() =>
            {
                self.pending_text.lock_recovering().insert(request_id);
                SessionResult::Pending { request_id }
            }
            _ => SessionResult::Error {
                message: "replacement prepare workers are unavailable".into(),
            },
        }
    }

    /// Admit one buffer find (S03): the same snapshot admission as
    /// replacement, the same bounded worker pool, no plan slot (a find is
    /// read-only). An empty query is Idle and never dispatched.
    pub(super) fn text_find(
        &self,
        request_id: u64,
        request: crate::text_edit::FindRequest,
    ) -> SessionResult {
        if request.query.is_empty()
            && request.mode == flavite_text_search::matcher::MatchMode::Literal
        {
            return SessionResult::Error {
                message: crate::text_edit::IDLE_QUERY.to_owned(),
            };
        }
        let buffer_id = request.buffer_id;
        let text = match self.snapshot_for_revision(buffer_id, request.revision) {
            Ok(text) => text.materialize(),
            Err(result) => return result,
        };
        if self.text_queue_full() {
            return SessionResult::Busy;
        }
        match &self.text_jobs {
            Some(jobs)
                if jobs
                    .send(TextJob {
                        request_id,
                        text,
                        work: TextWork::Find(request),
                        cancelled: Arc::new(AtomicBool::new(false)),
                    })
                    .is_ok() =>
            {
                self.pending_text.lock_recovering().insert(request_id);
                SessionResult::Pending { request_id }
            }
            _ => SessionResult::Error {
                message: "find workers are unavailable".into(),
            },
        }
    }

    /// Replace plan computation (FEUX-0006 E-5): compute-only replacement
    /// plan over scope spans. Read-only: no plan registry, no mutation.
    /// An empty query is Idle and never dispatched.
    pub(super) fn text_replace_plan(
        &self,
        request_id: u64,
        request: crate::text_edit::ReplacePlanRequest,
    ) -> SessionResult {
        if request.query.is_empty()
            && request.mode == flavite_text_search::matcher::MatchMode::Literal
        {
            return SessionResult::Error {
                message: crate::text_edit::IDLE_QUERY.to_owned(),
            };
        }
        let buffer_id = request.buffer_id;
        let text = match self.snapshot_for_revision(buffer_id, request.revision) {
            Ok(text) => text.materialize(),
            Err(result) => return result,
        };
        if self.text_queue_full() {
            return SessionResult::Busy;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        match &self.text_jobs {
            Some(jobs)
                if jobs
                    .send(TextJob {
                        request_id,
                        text,
                        work: TextWork::ReplacePlan(request),
                        cancelled: cancelled.clone(),
                    })
                    .is_ok() =>
            {
                self.pending_text.lock_recovering().insert(request_id);
                self.text_cancels
                    .lock_recovering()
                    .insert(request_id, cancelled);
                SessionResult::Pending { request_id }
            }
            _ => SessionResult::Error {
                message: "replace plan workers are unavailable".into(),
            },
        }
    }

    /// Admit one document-wide match collection (FEUX-0002 E-10): the same
    /// snapshot admission and bounded worker pool as find; read-only. An
    /// empty literal query is Idle and never dispatched.
    pub(super) fn text_select_matches(
        &self,
        request_id: u64,
        request: crate::text_select::SelectMatchesRequest,
    ) -> SessionResult {
        use flavite_text_search::matcher::MatchMode;
        if request.query.is_empty() && request.mode == MatchMode::Literal {
            return SessionResult::Error {
                message: crate::text_edit::IDLE_QUERY.to_owned(),
            };
        }
        let text = match self.snapshot_for_revision(request.buffer_id, request.revision) {
            Ok(text) => text.materialize(),
            Err(result) => return result,
        };
        if self.text_queue_full() {
            return SessionResult::Busy;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        match &self.text_jobs {
            Some(jobs)
                if jobs
                    .send(TextJob {
                        request_id,
                        text,
                        work: TextWork::SelectMatches(request),
                        cancelled: cancelled.clone(),
                    })
                    .is_ok() =>
            {
                self.pending_text.lock_recovering().insert(request_id);
                self.text_cancels
                    .lock_recovering()
                    .insert(request_id, cancelled);
                SessionResult::Pending { request_id }
            }
            _ => SessionResult::Error {
                message: "find workers are unavailable".into(),
            },
        }
    }

    /// `editor.keep_matching` (FEUX-0006 E-4): filter selections to those
    /// containing at least one match.
    pub(super) fn text_keep_matching(
        &self,
        request_id: u64,
        request: crate::text_select::KeepMatchingRequest,
    ) -> SessionResult {
        if request.query.is_empty()
            && request.mode == flavite_text_search::matcher::MatchMode::Literal
        {
            return SessionResult::Error {
                message: crate::text_edit::IDLE_QUERY.to_owned(),
            };
        }
        let text = match self.snapshot_for_revision(request.buffer_id, request.revision) {
            Ok(text) => text.materialize(),
            Err(result) => return result,
        };
        if self.text_queue_full() {
            return SessionResult::Busy;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        match &self.text_jobs {
            Some(jobs)
                if jobs
                    .send(TextJob {
                        request_id,
                        text,
                        work: TextWork::KeepMatching(request),
                        cancelled: cancelled.clone(),
                    })
                    .is_ok() =>
            {
                self.pending_text.lock_recovering().insert(request_id);
                self.text_cancels
                    .lock_recovering()
                    .insert(request_id, cancelled);
                SessionResult::Pending { request_id }
            }
            _ => SessionResult::Error {
                message: "find workers are unavailable".into(),
            },
        }
    }

    /// Cancel one pending match collection (FEUX-0002 E-11): the worker
    /// stops (or skips), the dispatch drops the outcome, and no completion
    /// is recorded. Cancelling a terminal/unknown request is a typed
    /// refusal.
    pub(super) fn text_cancel(&self, request_id: u64) -> SessionResult {
        let Some(flag) = self
            .text_cancels
            .lock_recovering()
            .get(&request_id)
            .cloned()
        else {
            return SessionResult::Error {
                message: "UnknownSelectionCollection".into(),
            };
        };
        flag.store(true, Ordering::Release);
        self.pending_text.lock_recovering().remove(&request_id);
        SessionResult::Success(CommandResult::SelectionCollectionCancelled { request_id })
    }

    /// Shared admission guard: at most [`TEXT_QUEUE_MAX`] text jobs may be
    /// queued across both workers (NFR-10); beyond that the caller gets an
    /// explicit Busy instead of unbounded queue growth.
    pub(super) fn text_queue_full(&self) -> bool {
        self.text_queue
            .as_ref()
            .is_some_and(|queue| queue.len() >= TEXT_QUEUE_MAX)
    }

    pub(super) fn text_plans_full(&self) -> bool {
        let plans = self.text_plans.lock_recovering();
        plans
            .values()
            .filter(|entry| entry.consumed.is_none())
            .count()
            >= MAX_UNCONSUMED_TEXT_PLANS
    }

    /// Fetch (or populate) the shared immutable snapshot for a revision,
    /// with the buffer/revision guards both text admissions require. The
    /// text is returned as an immutable root (O(1)); callers materialize
    /// on their own worker/thread side of the channel boundary (RFC-0011
    /// D-11) — never under the manager or cache locks.
    #[allow(clippy::result_large_err)] // SessionResult is the existing typed facade outcome.
    pub(super) fn snapshot_for_revision(
        &self,
        buffer_id: BufferId,
        revision: Revision,
    ) -> Result<flavite_buffer::chunks::DocumentText, SessionResult> {
        let manager = self.buffer_manager.lock_recovering();
        let Some(buffer) = manager.get_buffer_by_id(buffer_id) else {
            return Err(SessionResult::Error {
                message: "Buffer not found".into(),
            });
        };
        if buffer.revision() != revision {
            return Err(SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            });
        }
        let mut cache = self.shared_snapshots.lock_recovering();
        Ok(match cache.get(&buffer_id) {
            Some((cached, text, _)) if *cached == revision => text.clone(),
            _ => {
                let text = buffer.model().document_text();
                let hint = last_edit_hint(buffer.model().last_transition_ops());
                cache.insert(buffer_id, (revision, text.clone(), hint));
                text
            }
        })
    }

    /// Install one prepared replacement (D-06): the plan id names a
    /// core-issued candidate; buffer/revision guards re-run at install;
    /// one isolated Undo unit is recorded; the consumed result replays for
    /// the retry window. Expired/unknown plans return Gone without effect.
    pub(super) fn apply_replace(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        plan_id: u128,
    ) -> SessionResult {
        self.sweep_text_plans();
        let now = std::time::Instant::now();
        let entry = {
            let plans = self.text_plans.lock_recovering();
            plans.get(&plan_id).map(|entry| {
                (
                    entry.ops.clone(),
                    entry.match_count,
                    entry.options_digest,
                    entry.buffer_id,
                    entry.revision,
                    entry.consumed.as_ref().map(|(at, _)| *at),
                )
            })
        };
        let Some((ops, _match_count, _digest, entry_buffer, entry_revision, consumed_at)) = entry
        else {
            return SessionResult::ActionRequired {
                code: "text-plan-expired",
                data: None,
            };
        };
        if let Some(receipt) = consumed_at
            .filter(|at| now.duration_since(*at) < TEXT_PLAN_RESULT_TTL)
            .and_then(|_| {
                let plans = self.text_plans.lock_recovering();
                plans
                    .get(&plan_id)
                    .and_then(|entry| entry.consumed.as_ref().map(|(_, receipt)| receipt.clone()))
            })
        {
            return receipt;
        }
        let _ = _match_count;
        let _ = _digest;
        if entry_buffer != buffer_id {
            return SessionResult::Error {
                message: "replacement plan belongs to another buffer".into(),
            };
        }
        if entry_revision != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: entry_revision,
                actual: revision,
            };
        }
        let result = {
            let mut manager = self.buffer_manager.lock_recovering();
            let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
                return SessionResult::Error {
                    message: "Buffer no longer open".into(),
                };
            };
            if buffer.revision() != entry_revision {
                return SessionResult::StaleRevision {
                    buffer_id,
                    expected: entry_revision,
                    actual: buffer.revision(),
                };
            }
            match buffer
                .apply_local_edits_with_policy(&ops, flavite_buffer::undo::UndoPolicy::Isolated)
            {
                Ok((new_revision, _)) => {
                    // RFC-0011 D-11: replace applies are transitions; the
                    // plan is a multi-op batch (hint `None`).
                    self.publish_shared_text(buffer, None);
                    SessionResult::Success(CommandResult::EditsApplied {
                        buffer_id,
                        new_revision,
                        movement: None,
                        after_selections: None,
                        unit: None,
                    })
                }
                Err(flavite_buffer::model::BatchError::LimitExceeded { needed, budget }) => {
                    SessionResult::HistoryLimitExceeded {
                        buffer_id,
                        needed,
                        budget,
                        busiest_buffer: None,
                    }
                }
                Err(_) => SessionResult::Error {
                    message: "prepared batch no longer applies".into(),
                },
            }
        };
        {
            let mut plans = self.text_plans.lock_recovering();
            if let Some(entry) = plans.get_mut(&plan_id) {
                entry.consumed = Some((now, result.clone()));
            }
        }
        result
    }

    /// Core-issued finder id (128-bit; hex on the wire).
    pub(super) fn next_finder_id(&self) -> u128 {
        let counter = self.finder_counter.fetch_add(1, Ordering::Relaxed);
        (u128::from(self.finder_nonce) << 64) | u128::from(counter)
    }

    /// Core-issued preview id (128-bit; hex on the wire).
    pub(super) fn next_preview_id(&self) -> u128 {
        let counter = self.preview_counter.fetch_add(1, Ordering::Relaxed);
        (u128::from(self.preview_nonce) << 64) | u128::from(counter)
    }

    /// The read surface vault scan workers use (RFC-0006 S07).
    #[must_use]
    pub fn preview_ctx(&self) -> crate::replace::preview::PreviewCtx {
        crate::replace::preview::PreviewCtx {
            actor: self.actor.clone(),
            manager: Arc::clone(&self.buffer_manager),
            root: self.identity.root.clone(),
            vault_uuid: self.identity.uuid,
        }
    }

    /// The durable-replacement coordinator context (RFC-0006 S08/S09).
    #[must_use]
    pub fn coordinator_ctx(&self) -> crate::replace::CoordinatorCtx {
        crate::replace::CoordinatorCtx {
            actor: self.actor.clone(),
            root: self.identity.root.clone(),
            data_dir: self.data_dir.clone(),
            vault_uuid: self.identity.uuid,
            leases: Arc::clone(&self.leases),
            manager: Arc::clone(&self.buffer_manager),
            recovery_writer: self.recovery_writer.clone(),
        }
    }

    /// The resolved private OS data directory.
    #[must_use]
    pub fn resolved_data_dir(&self) -> Option<PathBuf> {
        crate::identity::resolve_data_dir(self.data_dir.as_deref())
    }

    /// Shared per-note source leases (RFC-0006 S08/D-10).
    #[must_use]
    pub fn source_leases(&self) -> Arc<crate::source_leases::SourceLeaseRegistry> {
        Arc::clone(&self.leases)
    }

    /// Load (or create) the vault operation key (RFC-0006 §6.9). The key
    /// store lives inside the vault (`.flavite/operations/key.bin`);
    /// inability to protect it refuses applicable replacement operations.
    pub fn operation_key(&self) -> Result<crate::replace::OperationKey, String> {
        crate::operation_key::load_or_create_key_at_vault(&self.identity.root, &self.identity.uuid)
            .map_err(|error| error.to_string())
    }
}
