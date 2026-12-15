use super::*;

impl Flavite {
    /// Drain lossless terminal results for admitted asynchronous operations.
    /// Results are correlated to the original public invocation ID.
    ///
    /// This is the only way completions enter the api tier, so it wakes any
    /// parked [`Flavite::wait_for_operation`] when it returns a non-empty
    /// batch. The notify fires AFTER conversion: a woken waiter observes
    /// fully converted results (pending/id bookkeeping done), never a
    /// half-installed one. Waiters additionally re-check under the same
    /// backlog mutex they park on, so the edge cannot be lost.
    pub fn drain_operation_completions(&self) -> Vec<OperationCompletion> {
        let _turn = self.ingress.lock_recovering();
        let completions: Vec<_> = self
            .session
            .drain_operation_completions()
            .into_iter()
            .map(|completion| {
                let request_id = self
                    .operation_ids
                    .lock_recovering()
                    .remove(&completion.request_id)
                    .unwrap_or(completion.request_id);
                self.pending_requests.lock_recovering().remove(&request_id);
                let result = self.convert_session_result(completion.result, request_id);
                OperationCompletion { request_id, result }
            })
            .collect();
        if !completions.is_empty() {
            self.backlog_cv.notify_all();
        }
        completions
    }

    /// Wait for one admitted operation to reach a terminal result.
    ///
    /// Parks on the backlog's own condvar (Q5/S7): this loop performs no
    /// sleeping poll. The park predicate watches BOTH delivery signals —
    /// "my result is not yet in the backlog" AND "the operation is still
    /// pending" — evaluated under the same mutexes the producers mutate, so
    /// neither a sibling waiter's backlog insert nor another thread's
    /// `drain_operation_completions` (which removes the pending mark) can
    /// be missed: a state change before the park is visible to the
    /// predicate, a change after is delivered by the notify. The 25 ms
    /// tick remains only the absolute ceiling. The `Rejected{Unavailable}`
    /// semantics for unknown/already-drained ids are byte-for-byte the
    /// former ones.
    pub fn wait_for_operation(&self, request_id: RequestId) -> ExecutionResult {
        loop {
            if let Some(result) = self.terminal_backlog.lock_recovering().remove(&request_id) {
                return result;
            }
            if !self
                .pending_requests
                .lock_recovering()
                .contains(&request_id)
            {
                return ExecutionResult::Rejected(
                    RejectedResult::with_request(RejectionReason::Unavailable, request_id)
                        .with_message("operation is not pending or has already been drained"),
                );
            }
            let mut parked_backlog = false;
            for completion in self.drain_operation_completions() {
                if completion.request_id == request_id {
                    return completion.result;
                }
                self.terminal_backlog
                    .lock_recovering()
                    .insert(completion.request_id, completion.result);
                parked_backlog = true;
            }
            if parked_backlog {
                // The drain-level notify fired BEFORE these sibling results
                // were visible in the backlog; this one closes that window
                // for every other parked waiter.
                self.backlog_cv.notify_all();
            }
            let backlog = self.terminal_backlog.lock_recovering();
            let _waited = wait_result_recovering(self.backlog_cv.wait_timeout_while(
                backlog,
                WAIT_TICK,
                |backlog| {
                    !backlog.contains_key(&request_id)
                        && self
                            .pending_requests
                            .lock_recovering()
                            .contains(&request_id)
                },
            ));
        }
    }

    /// Get a revisioned read view of a buffer.
    ///
    /// Returns the current text and metadata for a buffer at a specific revision.
    pub fn get_buffer_view(
        &self,
        buffer_id: BufferId,
        revision: Option<Revision>,
    ) -> Result<BufferView, FlaviteError> {
        let snapshot = self
            .session
            .shared_buffer_snapshot(buffer_id, revision)
            .map_err(|error| match error {
                flavite_vault::session::BufferSnapshotError::NotFound(id) => {
                    FlaviteError::BufferNotFound(id)
                }
                flavite_vault::session::BufferSnapshotError::Stale { expected, actual } => {
                    FlaviteError::StaleBufferView { expected, actual }
                }
            })?;
        Ok(BufferView {
            buffer_id: snapshot.buffer_id.as_u64(),
            revision: snapshot.revision.as_u64(),
            // Serialized surface: materialize at serialization time
            // (client-paced; RFC-0011 FR-9).
            text: snapshot.text.materialize().to_string(),
            base_hash: snapshot
                .base_hash
                .map_or_else(Vec::new, |hash| hash.to_vec()),
            state: snapshot.state,
            path: snapshot.path,
            source_format: snapshot.source_format,
        })
    }

    /// Get a shared immutable view for in-process consumers such as multiple
    /// editor tabs. Serialized API consumers continue to use [`BufferView`].
    pub fn get_shared_buffer_view(
        &self,
        buffer_id: BufferId,
        revision: Option<Revision>,
    ) -> Result<SharedBufferView, FlaviteError> {
        let snapshot = self
            .session
            .shared_buffer_snapshot(buffer_id, revision)
            .map_err(|error| match error {
                flavite_vault::session::BufferSnapshotError::NotFound(id) => {
                    FlaviteError::BufferNotFound(id)
                }
                flavite_vault::session::BufferSnapshotError::Stale { expected, actual } => {
                    FlaviteError::StaleBufferView { expected, actual }
                }
            })?;
        Ok(SharedBufferView {
            buffer_id: snapshot.buffer_id.as_u64(),
            revision: snapshot.revision.as_u64(),
            text: snapshot.text,
            base_hash: snapshot
                .base_hash
                .map_or_else(Vec::new, |hash| hash.to_vec()),
            state: snapshot.state,
            path: snapshot.path,
            source_format: snapshot.source_format,
            last_edit: snapshot.last_edit,
        })
    }

    /// Current index and watcher summary for CLI and diagnostics.
    pub fn vault_info(&self) -> Result<VaultInfo, FlaviteError> {
        let version = self.session.version().map_err(FlaviteError::IndexError)?;
        let db_path = crate::doctor::cache_db_path(&self.vault_ref.root, self.vault_ref.uuid);
        let (note_count, tantivy_generation) = if db_path.exists() {
            let connection = rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|error| FlaviteError::IndexError(error.to_string()))?;
            let count = u64::try_from(connection.query_row(
                "SELECT count(*) FROM notes",
                [],
                |row| row.get::<_, i64>(0),
            )?)
            .map_err(|error| FlaviteError::IndexError(error.to_string()))?;
            let committed = connection
                .query_row(
                    "SELECT value FROM meta WHERE key='tantivy_committed_generation'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            (count, committed)
        } else {
            (0, 0)
        };
        Ok(VaultInfo {
            note_count,
            epoch: version.epoch.value(),
            generation: version.generation.value(),
            tantivy_generation,
            watcher_enabled: self
                .owned_vault
                .as_ref()
                .is_some_and(Vault::watcher_enabled),
            drift_found_total: self.drift_found_total(),
            autosave_failures_total: self.session.autosave_failures_total(),
            rename_items_skipped_total: self.session.rename_items_skipped_total(),
        })
    }

    /// Query the index with an explicit result limit.
    pub fn query_with_limit(
        &self,
        query: &crate::Query,
        limit: usize,
    ) -> Result<QueryResult, FlaviteError> {
        if query.contains_text() {
            // The general query endpoint is structural-only (§6.1): a text
            // AST returns UnsupportedTextPredicate, never an empty success.
            return Err(FlaviteError::UnsupportedTextPredicate);
        }
        let page = self
            .session
            .structural_page(query.clone(), limit.saturating_add(1))
            .map_err(FlaviteError::IndexError)?;
        let has_more = page.items.len() > limit;
        let rows = page.items.into_iter().take(limit);
        Ok(QueryResult {
            notes: rows
                .map(|row| NoteResult {
                    note_id: row.note_id,
                    path: row.path,
                    title: row.title,
                    excerpt: row.excerpt,
                })
                .collect(),
            epoch: page.epoch,
            generation: page.generation,
            has_more,
        })
    }

    /// Start (or refresh) one materialized saved-content search session
    /// (`search.start`, §6.1). Blocking; callers must not invoke this on a
    /// UI or SQL-actor turn. The returned page carries the frozen snapshot
    /// provenance, the exact total and the continuation token.
    ///
    /// # Errors
    /// Returns `CapabilityDenied` when the presented grants lack ReadNotes,
    /// else the typed session error mapped onto [`FlaviteError`].
    pub fn search_start(
        &self,
        capabilities: &[crate::Capability],
        options: crate::search_sessions::SearchQueryOptions,
    ) -> Result<crate::search_sessions::SearchPageMaterialized, FlaviteError> {
        self.queries
            .search_sessions()
            .start(options, capabilities)
            .map_err(map_session_error)
    }

    /// Fetch one search-session page by continuation token
    /// (`search.page`). Idempotent replay; the frozen snapshot never
    /// changes within a session. Session permissions are intersected again
    /// at every page (§6.3): the presented grants and the session's stored
    /// snapshot must both cover ReadNotes.
    ///
    /// # Errors
    /// Returns `CapabilityDenied` when ReadNotes is not presented, else the
    /// typed session error mapped onto [`FlaviteError`].
    pub fn search_page(
        &self,
        capabilities: &[crate::Capability],
        token: &crate::search_sessions::PageToken,
    ) -> Result<crate::search_sessions::SearchPageMaterialized, FlaviteError> {
        self.queries
            .search_sessions()
            .page(token, capabilities)
            .map_err(map_session_error)
    }

    /// Explicitly close one search session (`search.close`) and drop its
    /// spool.
    ///
    /// # Errors
    /// Returns `CapabilityDenied` when ReadNotes is not presented, else the
    /// typed session error mapped onto [`FlaviteError`].
    pub fn search_close(
        &self,
        capabilities: &[crate::Capability],
        session: crate::search_sessions::SearchSessionId,
    ) -> Result<(), FlaviteError> {
        self.queries
            .search_sessions()
            .close(capabilities, session)
            .map_err(map_session_error)
    }

    /// Query the index on behalf of a capability-bearing API consumer.
    pub fn query_as(
        &self,
        capabilities: &[crate::Capability],
        query: &crate::Query,
        limit: usize,
    ) -> Result<QueryResult, FlaviteError> {
        if !capabilities
            .iter()
            .any(|grant| grant.covers(&crate::Capability::ReadNotes, None))
        {
            return Err(FlaviteError::CapabilityDenied("ReadNotes"));
        }
        self.query_with_limit(query, limit)
    }
}

/// Map a typed session error onto the facade error: a capability denial
/// keeps the facade's denial kind; everything else stays the typed session
/// error.
pub(super) fn map_session_error(error: crate::search_sessions::SearchSessionError) -> FlaviteError {
    match error {
        crate::search_sessions::SearchSessionError::Denied(name) => {
            FlaviteError::CapabilityDenied(name)
        }
        other => FlaviteError::SearchSession(other),
    }
}
