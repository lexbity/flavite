use super::*;

impl Session {
    /// Read a bounded native-identity note catalog snapshot for workspace
    /// shells and pickers. Read-only; errors surface as retryable states.
    pub fn note_catalog(
        &self,
        limit: usize,
        after: Option<flavite_index::NoteCatalogCursor>,
    ) -> Result<flavite_index::NoteCatalogPage, String> {
        self.actor.note_catalog(limit, after)
    }

    /// Resolve a target through the shared index resolver for editor
    /// decorations or navigation previews.
    pub fn resolve_target(
        &self,
        target_key: String,
        raw_target: String,
        is_embed: bool,
        source_path_key: Option<String>,
    ) -> Result<flavite_index::resolver::Resolution, String> {
        self.actor
            .resolve_target(target_key, raw_target, is_embed, source_path_key)
    }

    /// Read the saved bytes of one note directly from the vault actor.
    ///
    /// This is a read-only bounded snapshot of saved content for query
    /// workers; it never touches open-buffer state or the driving turn.
    ///
    /// # Errors
    /// Returns the actor error text when the read cannot be served.
    pub fn read_saved_note(&self, path: &Path) -> Result<Option<Vec<u8>>, String> {
        self.actor
            .read_file(path.to_path_buf())
            .map_err(|error| error.to_string())
    }

    pub fn validate_attachment_open(&self, relative: &Path) -> Result<PathBuf, String> {
        if relative.is_absolute()
            || relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err("Invalid vault path".into());
        }
        self.actor
            .validate_attachment_open(self.root().join(relative))
    }
    /// Worker-only capped, contained vault content read.
    pub fn read_content_bounded(
        &self,
        relative: &Path,
        max: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        if relative.is_absolute()
            || relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err("Invalid vault path".into());
        }
        self.actor.read_bounded(self.root().join(relative), max)
    }

    /// Evaluate one saved-content search against a coherent captured
    /// snapshot (synchronous seam for graph filter membership; search
    /// sessions use the async capture handshake).
    ///
    /// # Errors
    /// Returns the actor error text when evaluation fails.
    pub fn evaluate_saved_search(
        &self,
        query: flavite_index::query::Query,
        limit: usize,
    ) -> Result<flavite_index::SearchPage, String> {
        self.actor.evaluate_saved_search(query, limit)
    }

    /// Begin the ordered search-snapshot capture handshake (D-07): the
    /// caller establishes its own SQL snapshot when signalled, acks the
    /// generation it read, and then waits asynchronously for the searcher.
    ///
    /// # Errors
    /// Returns the actor error text when the handshake cannot begin.
    pub fn begin_search_capture(
        &self,
    ) -> Result<crate::search_capture::SearchCaptureHandshake, String> {
        self.actor.begin_search_capture()
    }

    /// The vault identity this session serves.
    #[must_use]
    pub fn vault_uuid(&self) -> uuid::Uuid {
        self.identity.uuid
    }

    /// Execute a structural-only query page (§6.1: text predicates are
    /// rejected explicitly by the index, never an empty success).
    ///
    /// # Errors
    /// Returns the typed text rejection or the actor error text.
    pub fn structural_page(
        &self,
        query: flavite_index::query::Query,
        limit: usize,
    ) -> Result<flavite_index::SearchPage, String> {
        self.actor.structural_query(query, limit)
    }

    /// List a note's bounded local-history records, newest first (W10).
    ///
    /// # Errors
    /// Returns the actor error text when history is unavailable.
    pub fn note_history(
        &self,
        path: &Path,
        limit: usize,
    ) -> Result<Vec<crate::history::HistoryEntry>, String> {
        self.actor
            .history_for_note(native_note_key(path, &self.identity.root), limit)
    }

    /// Read one content-addressed history snapshot, bounded (W10).
    ///
    /// # Errors
    /// Returns the actor error text when the snapshot cannot be served.
    pub fn read_history_snapshot(&self, hash: &str) -> Result<Vec<u8>, String> {
        self.actor
            .read_history_snapshot(hash.to_owned(), crate::history::MAX_HISTORY_READ_BYTES)
    }

    /// Issue a core-semantic-link client namespace token (W05 §9.1). The
    /// token is process-local and never persisted (FR-26).
    #[must_use]
    pub fn new_link_client(&self) -> crate::link::ClientToken {
        let token = crate::link::ClientToken(u128::from(uuid::Uuid::now_v7().as_u64_pair().1));
        self.link_plans.lock_recovering().register_client(token);
        token
    }

    /// Cancel an uncommitted gesture; late worker results cannot revive it.
    pub fn cancel_link_intent(&self, intent: crate::link::LinkIntent) {
        self.link_plans.lock_recovering().cancel(intent);
    }

    /// Read the immutable canonical publication without actor IO.
    pub fn resolver_catalog(
        &self,
    ) -> Result<Arc<flavite_index::catalog::ResolverCatalog>, &'static str> {
        self.actor.resolver_catalog()
    }

    /// Resolve source authority from a semantic plan, never a caller path.
    pub fn link_plan_source(
        &self,
        intent: crate::link::LinkIntent,
        plan_id: u128,
    ) -> Option<BufferId> {
        self.link_plans
            .lock_recovering()
            .source_for(intent, plan_id)
            .map(BufferId::from)
    }
    /// Native path for an open buffer without cloning note contents.
    pub fn buffer_path(&self, buffer: BufferId) -> Option<PathBuf> {
        self.buffer_manager
            .lock_recovering()
            .path_for_id(buffer)
            .cloned()
    }

    /// Admit one semantic-link prepare request under the ingress turn; the
    /// expensive proof work runs on the bounded link worker pool (W05 §9.2).
    pub(super) fn prepare_link(
        &self,
        request: crate::link::LinkPrepareRequest,
        _caller_request_id: u64,
    ) -> SessionResult {
        // Every accepted asynchronous operation shares the Session namespace;
        // a caller request number must not collide with an open/save/structure
        // receipt and overwrite the facade's correlation map.
        let request_id = self.next_request_id();
        let admission = {
            let mut store = self.link_plans.lock_recovering();
            store.admit_prepare(&request)
        };
        match admission {
            Err(reason) => SessionResult::LinkRejected { reason },
            Ok(crate::link::PrepareAdmission::Proceed) => match &self.link_jobs {
                Some(jobs) => {
                    let intent = request.intent;
                    if jobs
                        .send(LinkJob {
                            request_id,
                            request,
                        })
                        .is_err()
                    {
                        self.link_plans.lock_recovering().fail_prepare(intent);
                        return SessionResult::LinkRejected {
                            reason: crate::link::LinkInsertionError::Busy,
                        };
                    }
                    SessionResult::Pending { request_id }
                }
                None => {
                    self.link_plans
                        .lock_recovering()
                        .fail_prepare(request.intent);
                    SessionResult::LinkRejected {
                        reason: crate::link::LinkInsertionError::Busy,
                    }
                }
            },
        }
    }

    /// Commit one prepared semantic link with one guarded edit under the
    /// serialized mutation authority (W05 §9.2: TTL, revision, epoch, and
    /// target identity are revalidated; the plan is consumed exactly once
    /// and the terminal outcome is recorded atomically with the edit).
    pub(super) fn commit_link(
        &self,
        intent: crate::link::LinkIntent,
        plan_id: u128,
        removal: bool,
    ) -> SessionResult {
        use crate::link::{CommitAdmission, LinkOutcome};
        let admission = {
            let mut store = self.link_plans.lock_recovering();
            store.admit_commit(&intent, plan_id, removal)
        };
        let plan = match admission {
            Err(reason) => return SessionResult::LinkRejected { reason },
            Ok(CommitAdmission::Cached(outcome)) => {
                return match outcome {
                    Ok(LinkOutcome::Applied {
                        buffer_id,
                        new_revision,
                    }) => SessionResult::Success(if removal {
                        CommandResult::EditsApplied {
                            buffer_id: BufferId::from(buffer_id),
                            new_revision: Revision::new(new_revision),
                            movement: None,
                            after_selections: None,
                            unit: None,
                        }
                    } else {
                        CommandResult::LinkInserted {
                            buffer_id: BufferId::from(buffer_id),
                            new_revision: Revision::new(new_revision),
                        }
                    }),
                    Err(reason) => SessionResult::LinkRejected { reason },
                };
            }
            Ok(CommitAdmission::Proceed(plan)) => plan,
        };
        // Buffer state and revision guards.
        let state = self
            .buffer_manager
            .lock_recovering()
            .get_buffer_by_id(BufferId::from(plan.source.buffer_id))
            .map(|buffer| (buffer.state(), buffer.revision().as_u64()));
        let Some((state, actual_revision)) = state else {
            let mut store = self.link_plans.lock_recovering();
            store.record_outcome(
                &intent,
                crate::link::fingerprint_insert_public(plan_id),
                Err(crate::link::LinkInsertionError::StaleSource {
                    expected: plan.source.revision,
                    actual: 0,
                }),
            );
            return SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::StaleSource {
                    expected: plan.source.revision,
                    actual: 0,
                },
            };
        };
        if actual_revision != plan.source.revision {
            self.link_plans.lock_recovering().record_outcome(
                &intent,
                crate::link::fingerprint_insert_public(plan_id),
                Err(crate::link::LinkInsertionError::StaleSource {
                    expected: plan.source.revision,
                    actual: actual_revision,
                }),
            );
            return SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::StaleSource {
                    expected: plan.source.revision,
                    actual: actual_revision,
                },
            };
        }
        if !matches!(
            state,
            flavite_buffer::state::BufferState::Clean | flavite_buffer::state::BufferState::Dirty
        ) {
            let name = match state {
                flavite_buffer::state::BufferState::Conflicted => "Conflicted",
                flavite_buffer::state::BufferState::Orphaned => "Orphaned",
                _ => "Unavailable",
            };
            self.link_plans.lock_recovering().record_outcome(
                &intent,
                crate::link::fingerprint_insert_public(plan_id),
                Err(crate::link::LinkInsertionError::BufferStateNeedsDecision { state: name }),
            );
            return SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::BufferStateNeedsDecision { state: name },
            };
        }
        // Canonical catalog revalidation: same epoch, target still resolves
        // to the exact planned entity (never retarget by title).
        let catalog = match self.actor.resolver_catalog() {
            Ok(catalog) => catalog,
            Err(_) => {
                return SessionResult::LinkRejected {
                    reason: crate::link::LinkInsertionError::Busy,
                };
            }
        };
        if catalog.epoch != plan.validated_epoch || catalog.generation < plan.validated_generation {
            self.link_plans.lock_recovering().record_outcome(
                &intent,
                crate::link::fingerprint_insert_public(plan_id),
                Err(crate::link::LinkInsertionError::StaleEpoch),
            );
            return SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::StaleEpoch,
            };
        }
        let resolution = catalog.resolve_at_path(
            &flavite_syntax::text::fold_key(&plan.target_raw),
            &plan.target_raw,
            plan.target_is_embed,
            plan.source_path_key.as_deref().map(std::path::Path::new),
        );
        let current_id = if plan.target_is_attachment {
            resolution.attachment.as_ref().map(|a| a.att_id)
        } else {
            resolution.note.as_ref().map(|n| n.note_id)
        };
        if if plan.target_is_unresolved {
            !resolution.is_unresolved
        } else {
            current_id != Some(plan.target_entity_id)
        } {
            self.link_plans.lock_recovering().record_outcome(
                &intent,
                crate::link::fingerprint_insert_public(plan_id),
                Err(crate::link::LinkInsertionError::TargetRetargeted),
            );
            return SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::TargetRetargeted,
            };
        }
        // One guarded edit: a single-op batch is one undo-tree unit.
        let (start, end, replacement) = plan.edit.clone();
        let mut edit = flavite_buffer::EditOp::new(
            flavite_syntax::text::Span::new(
                flavite_syntax::text::TextByte(start),
                flavite_syntax::text::TextByte(end),
            ),
            replacement,
        );
        edit.boundary = true;
        let applied = self.apply_edits(
            BufferId::from(plan.source.buffer_id),
            Revision::new(plan.source.revision),
            vec![edit],
            flavite_buffer::undo::UndoPolicy::Isolated,
            None,
            None,
        );
        let result = match applied {
            SessionResult::Success(CommandResult::EditsApplied {
                buffer_id,
                new_revision,
                ..
            }) => SessionResult::Success(CommandResult::LinkInserted {
                buffer_id,
                new_revision,
            }),
            SessionResult::StaleRevision {
                buffer_id: _,
                expected,
                actual,
            } => SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::StaleSource {
                    expected: expected.as_u64(),
                    actual: actual.as_u64(),
                },
            },
            SessionResult::Error { message } => SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::EditRejected(message),
            },
            other => SessionResult::LinkRejected {
                reason: crate::link::LinkInsertionError::EditRejected(format!("{other:?}")),
            },
        };
        // The terminal outcome is recorded atomically with the edit result:
        // a retry of the same gesture replays exactly this result.
        let cached: crate::link::CachedOutcome = match &result {
            SessionResult::Success(CommandResult::LinkInserted {
                buffer_id,
                new_revision,
            }) => Ok(LinkOutcome::Applied {
                buffer_id: buffer_id.as_u64(),
                new_revision: new_revision.as_u64(),
            }),
            SessionResult::LinkRejected { reason } => Err(reason.clone()),
            other => Err(crate::link::LinkInsertionError::EditRejected(format!(
                "{other:?}"
            ))),
        };
        self.link_plans.lock_recovering().record_outcome(
            &intent,
            crate::link::fingerprint_insert_public(plan_id),
            cached,
        );
        if removal
            && let SessionResult::Success(CommandResult::LinkInserted {
                buffer_id,
                new_revision,
            }) = result
        {
            return SessionResult::Success(CommandResult::EditsApplied {
                buffer_id,
                new_revision,
                movement: None,
                after_selections: None,
                unit: None,
            });
        }
        result
    }

    /// Process ready worker replies and return every terminal result that has
    /// not yet been presented to the host. This is lossless: completions stay
    /// queued until the host drains them.
    pub fn drain_operation_completions(&self) -> Vec<OperationCompletion> {
        let _turn = self.driving_turn.lock_recovering();
        self.pump_structure_completions();
        self.pump_link_completions();
        self.pump_text_completions();
        self.pump_replace_completions();
        self.pump_open_completions();
        self.pump_save_completions();
        self.pump_reconcile_completions();
        self.pump_rename_completions();
        self.completions.lock_recovering().drain(..).collect()
    }

    /// Drain lossy vault pulses for a host adapter.
    pub fn drain_pulses(&self) -> Vec<crate::channels::Pulse> {
        let mut events = Vec::new();
        while let Ok(event) = self.pulse.try_recv() {
            events.push(event);
        }
        events
    }

    /// Drain lossless, coalesced notices for a host adapter.
    pub fn drain_notices(&self) -> Vec<crate::channels::Notice> {
        self.drain_notices_limit(usize::MAX)
    }

    /// Drain at most `limit` lossless notices so an API host can apply
    /// acknowledgement credits without losing the producer's backlog.
    pub fn drain_notices_limit(&self, limit: usize) -> Vec<crate::channels::Notice> {
        let mut events = Vec::new();
        while events.len() < limit
            && let Ok(event) = self.notice.try_recv()
        {
            events.push(event);
        }
        events
    }

    /// Drain session observations, including external disk changes.
    pub fn drain_events(&self) -> Vec<SessionEvent> {
        let _turn = self.driving_turn.lock_recovering();
        self.pump_external_changes_inner();
        // Advisory mirror (NFR-5): fold process-local poison recoveries
        // recorded outside this Session (`sync::POISON_RECOVERIES`) into the
        // observable counter, monotonic-max so the mirror never rewinds.
        let live = crate::sync::POISON_RECOVERIES.load(Ordering::Relaxed);
        self.poison_recoveries_total
            .fetch_max(live, Ordering::Relaxed);
        self.session_events.lock_recovering().drain(..).collect()
    }

    /// Request a throttled verification after the host window gains focus.
    pub fn focus(&self) -> Result<(), String> {
        self.actor.focus().map_err(|error| error.to_string())
    }

    /// Return the cumulative number of disk drifts found by reconciliation.
    pub fn drift_found_total(&self) -> u64 {
        self.actor.drift_found_total()
    }

    /// Current index version from the single-writer actor.
    pub fn version(&self) -> Result<crate::types::Version, String> {
        self.actor.get_version().map_err(|error| error.to_string())
    }

    /// Acknowledge notice presentation. This never changes operation state.
    pub fn acknowledge_notice(&self, notice: &crate::channels::Notice) {
        self.notice.ack(notice);
    }

    /// CLI/headless convenience for commands that promise a disk mutation.
    /// GUI hosts use `drain_operation_completions` from their normal pump.
    /// Wait for a headless operation to reach its terminal result.
    ///
    /// Turn-free by contract (S6/Q4): the pumps are turn-free and command
    /// transitions self-serialize under `driving_turn` inside `execute`, so
    /// a waiting observer must not hold the turn that the producer needs to
    /// deliver its result. The one path that already holds the turn — the
    /// W12 `restore_recovery` implicit open inside `execute` — uses the
    /// dedicated `Session::wait_for_operation_holding_turn` entry, which
    /// must not re-acquire it (self-deadlock).
    pub fn wait_for_operation(&self, request_id: u64) -> SessionResult {
        self.wait_loop(request_id)
    }

    /// Wait while the driving turn is already held (W12: `restore_recovery`'s
    /// implicit open runs inside `execute`, which holds the turn;
    /// re-acquiring here would self-deadlock).
    pub(super) fn wait_for_operation_holding_turn(&self, request_id: u64) -> SessionResult {
        self.wait_loop(request_id)
    }

    /// Shared park-and-pump wait body for both entry points.
    ///
    /// Every pass pumps this thread's installers (worker replies become
    /// completions only inside the pump functions, so a lone waiter must
    /// pump itself), takes its own result losslessly, checks liveness, then
    /// parks on `completions_cv` until a recorded completion or the
    /// `WAIT_TICK` ceiling. No sleeping poll, no `driving_turn`.
    /// Worst-case lone-waiter added latency is 25 ms versus the old 1 ms
    /// busy-poll — accepted for headless paths: CPU per idle waiter drops
    /// from ~1,000 wakeups/s to ≤ 40/s (NFR-3/NFR-4).
    pub(super) fn wait_loop(&self, request_id: u64) -> SessionResult {
        loop {
            self.pump_external_changes_inner();
            self.pump_open_completions();
            self.pump_save_completions();
            self.pump_reconcile_completions();
            self.pump_rename_completions();
            self.pump_replace_completions();
            self.pump_text_completions();
            if let Some(result) = self.take_completion(request_id) {
                return result;
            }
            if !self.operation_in_flight(request_id) {
                return SessionResult::Error {
                    message: format!("unknown or already-drained operation {request_id}"),
                };
            }
            // No lost wakeups by construction: the completion check above
            // and the parking happen under the same `completions` mutex,
            // and `record_completion` holds that mutex while pushing, so a
            // completion recorded between the check and the park is visible
            // to the condition predicate before the waiter ever sleeps.
            let completions = self.completions.lock_recovering();
            crate::sync::observe_park(request_id);
            let _waited = crate::sync::wait_result_recovering(
                self.completions_cv
                    .wait_timeout_while(completions, WAIT_TICK, |queue| {
                        queue
                            .iter()
                            .all(|completion| completion.request_id != request_id)
                    }),
            );
        }
    }

    /// Remove and return the recorded result for `request_id`, leaving all
    /// other completions in place (the ledger stays lossless for other
    /// consumers such as `drain_operation_completions`).
    pub(super) fn take_completion(&self, request_id: u64) -> Option<SessionResult> {
        let mut completions = self.completions.lock_recovering();
        completions
            .iter()
            .position(|completion| completion.request_id == request_id)
            .map(|position| completions.remove(position).unwrap().result)
    }

    /// True while any flight can still deliver the terminal result for this
    /// request: a save (primary or coalesced successor), reconcile, rename,
    /// or open flight.
    pub(super) fn operation_in_flight(&self, request_id: u64) -> bool {
        self.save_flights.lock_recovering().values().any(|flight| {
            flight.request.request_id == request_id
                || flight
                    .queued
                    .as_ref()
                    .is_some_and(|request| request.request_id == request_id)
        }) || self
            .reconcile_flights
            .lock_recovering()
            .contains_key(&request_id)
            || self
                .rename_flights
                .lock_recovering()
                .contains_key(&request_id)
            || self
                .open_flights
                .lock_recovering()
                .values()
                .any(|flight| flight.request_ids.contains(&request_id))
            || self.pending_replace.lock_recovering().contains(&request_id)
            || self.pending_text.lock_recovering().contains(&request_id)
    }

    /// Record a terminal operation result and wake any parked waiters (S6).
    ///
    /// The ONLY writer of `OperationCompletion` into the queue: the ten
    /// former inline push sites all routed through here, which is what makes
    /// the notify edge auditable — one site, not ten. Admission remains
    /// bounded by the pending-save cap (unchanged).
    pub(super) fn record_completion(&self, request_id: u64, result: SessionResult) {
        self.completions
            .lock_recovering()
            .push_back(OperationCompletion { request_id, result });
        self.completions_cv.notify_all();
    }

    pub(super) fn pump_save_completions(&self) {
        let ready = {
            let mut flights = self.save_flights.lock_recovering();
            let ready_ids = flights
                .iter()
                .filter_map(|(buffer, flight)| match flight.response.try_recv() {
                    Ok(response) => Some((*buffer, response)),
                    Err(crossbeam::channel::TryRecvError::Empty) => None,
                    Err(crossbeam::channel::TryRecvError::Disconnected) => Some((
                        *buffer,
                        crate::actor::VaultActorResp::Error(
                            "save worker disconnected before returning a terminal result".into(),
                        ),
                    )),
                })
                .collect::<Vec<_>>();
            ready_ids
                .into_iter()
                .filter_map(|(buffer_id, response)| {
                    flights
                        .remove(&buffer_id)
                        .map(|flight| (buffer_id, flight, response))
                })
                .collect::<Vec<_>>()
        };

        for (buffer_id, flight, response) in ready {
            let operation_result = self.finish_save(&flight.request, &response);
            if self
                .autosave_requests
                .lock_recovering()
                .remove(&flight.request.request_id)
                && !matches!(&operation_result, SessionResult::Success(_))
            {
                self.record_autosave_failure(&flight.request.path, &operation_result);
            }
            self.record_completion(flight.request.request_id, operation_result);

            let Some(mut queued) = flight.queued else {
                continue;
            };
            match response {
                crate::actor::VaultActorResp::Saved(Ok(receipt)) => {
                    // The first save established a new disk base. Bind the
                    // queued immutable snapshot to those exact bytes before
                    // admitting its worker request.
                    queued.precondition = DiskPrecondition::Existing(receipt.hash);
                    queued.merge_base = flight.request.bytes.clone();
                    let buffer_is_live = self
                        .buffer_manager
                        .lock_recovering()
                        .get_buffer_by_id(BufferId::from(buffer_id))
                        .is_some();
                    if !buffer_is_live {
                        self.record_completion(
                            queued.request_id,
                            SessionResult::Error {
                                message: "queued save's buffer was closed before admission".into(),
                            },
                        );
                        continue;
                    }
                    match self.actor.submit_save(queued.clone()) {
                        Ok(response) => {
                            self.save_flights.lock_recovering().insert(
                                buffer_id,
                                SaveFlight {
                                    request: queued,
                                    response,
                                    queued: None,
                                },
                            );
                        }
                        Err(error) => self.record_completion(
                            queued.request_id,
                            SessionResult::Error {
                                message: error.to_string(),
                            },
                        ),
                    }
                }
                _ => self.record_completion(
                    queued.request_id,
                    SessionResult::Error {
                        message: format!(
                            "queued save was not admitted because save {} did not complete",
                            flight.request.request_id
                        ),
                    },
                ),
            }
        }
    }

    pub(super) fn pump_reconcile_completions(&self) {
        let ready = {
            let mut flights = self.reconcile_flights.lock_recovering();
            let ids = flights
                .iter()
                .filter_map(|(id, receiver)| match receiver.try_recv() {
                    Ok(response) => Some((*id, response)),
                    Err(crossbeam::channel::TryRecvError::Empty) => None,
                    Err(crossbeam::channel::TryRecvError::Disconnected) => Some((
                        *id,
                        crate::actor::VaultActorResp::Error(
                            "reconcile worker disconnected before returning a terminal result"
                                .into(),
                        ),
                    )),
                })
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|(id, response)| flights.remove(&id).map(|_| (id, response)))
                .collect::<Vec<_>>()
        };
        for (request_id, response) in ready {
            let result = match response {
                crate::actor::VaultActorResp::ReconcileComplete { summary, .. } => {
                    SessionResult::Success(CommandResult::ReconcileComplete { summary })
                }
                crate::actor::VaultActorResp::ReconcileSuperseded { by_request } => {
                    SessionResult::Superseded {
                        request_id,
                        by_request,
                    }
                }
                crate::actor::VaultActorResp::Error(message) => SessionResult::Error { message },
                _ => SessionResult::Error {
                    message: "reconcile worker returned an invalid response".into(),
                },
            };
            self.record_completion(request_id, result);
        }
    }

    pub(super) fn pump_rename_completions(&self) {
        let ready = {
            let mut flights = self.rename_flights.lock_recovering();
            let ids = flights
                .iter()
                .filter_map(|(id, (_, _, receiver))| match receiver.try_recv() {
                    Ok(response) => Some((*id, response)),
                    Err(crossbeam::channel::TryRecvError::Empty) => None,
                    Err(crossbeam::channel::TryRecvError::Disconnected) => Some((
                        *id,
                        crate::actor::VaultActorResp::Error(
                            "rename worker disconnected before returning a terminal result".into(),
                        ),
                    )),
                })
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|(id, response)| {
                    flights
                        .remove(&id)
                        .map(|(from, to, _)| (id, from, to, response))
                })
                .collect::<Vec<_>>()
        };
        for (request_id, from, to, response) in ready {
            let result = match response {
                crate::actor::VaultActorResp::Renamed(Ok(txn_id)) => {
                    SessionResult::Success(CommandResult::NoteRenamed { txn_id, from, to })
                }
                crate::actor::VaultActorResp::Renamed(Err(message))
                | crate::actor::VaultActorResp::Error(message) => SessionResult::Error { message },
                _ => SessionResult::Error {
                    message: "rename worker returned an invalid response".into(),
                },
            };
            self.record_completion(request_id, result);
        }
    }

    pub(super) fn finish_save(
        &self,
        request: &SaveRequest,
        response: &crate::actor::VaultActorResp,
    ) -> SessionResult {
        let path = request.path.clone();
        let buffer_id = BufferId::from(request.buffer_id);
        match response {
            crate::actor::VaultActorResp::Saved(Ok(receipt)) => {
                let revision = Revision::new(request.revision);
                let mut manager = self.buffer_manager.lock_recovering();
                if let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) {
                    buffer.handle_save_completed_revision(revision, &request.bytes);
                }
                let source_format = manager
                    .get_buffer_by_id(buffer_id)
                    .map(|buffer| buffer.model().source_format());
                drop(manager);
                if let Some(writer) = &self.recovery_writer {
                    let mut writer = writer.lock_recovering();
                    writer.retire_covered(buffer_id, revision);
                }
                self.absent_on_open.lock_recovering().remove(&path);
                // §6.10: an own save updates the hint binding with its exact
                // receipt hash. Plain BOM-less UTF-8 content binds nothing.
                if let Some(format) = source_format {
                    self.bind_save_hint(
                        &path,
                        format,
                        *blake3::hash(&request.bytes).as_bytes(),
                        &request.bytes,
                    );
                }
                SessionResult::Success(CommandResult::NoteSaved {
                    buffer_id,
                    saved_revision: revision,
                    path,
                    hash: receipt.hash.to_vec(),
                    epoch: Epoch::new(receipt.epoch),
                    generation: Generation::new(receipt.generation),
                })
            }
            crate::actor::VaultActorResp::Saved(Err(failure)) => {
                if failure.stage == SaveFailureStage::Compare {
                    if let Some(buffer) = self
                        .buffer_manager
                        .lock_recovering()
                        .get_buffer_by_id_mut(buffer_id)
                        && let Some(hash) = failure.current_hash
                    {
                        buffer.mark_conflicted_disk_hash(hash);
                    }
                    self.notice.send(crate::channels::Notice::Conflict {
                        note: flavite_buffer::manager::NoteRef::new(path.clone()),
                    });
                }
                if matches!(
                    failure.outcome,
                    DurabilityOutcome::ReplacedIndexPending
                        | DurabilityOutcome::ReplacedDurabilityUncertain
                        | DurabilityOutcome::OutcomeUnknown
                ) {
                    let mut manager = self.buffer_manager.lock_recovering();
                    if let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) {
                        let saved_hash = *blake3::hash(&request.bytes).as_bytes();
                        if failure.current_hash == Some(saved_hash) {
                            buffer.record_replaced_disk_snapshot(&request.bytes);
                        } else if let Some(hash) = failure.current_hash {
                            buffer.mark_conflicted_disk_hash(hash);
                        } else {
                            // No observed hash means replacement outcome
                            // remains unknown. The old precondition is kept,
                            // so another save cannot pass compare without a
                            // fresh worker observation.
                        }
                    }
                    drop(manager);
                    if failure.current_hash.is_some() {
                        self.absent_on_open.lock_recovering().remove(&path);
                    }
                }
                if failure.stage == SaveFailureStage::Compare {
                    SessionResult::Conflict { path }
                } else if failure.stage == SaveFailureStage::IndexApply
                    && failure.outcome == DurabilityOutcome::ReplacedIndexPending
                {
                    // W12: the bytes are durably on disk; only the index
                    // application is pending. Surfaced separately from the
                    // generic error so hosts can report save success and
                    // indexing failure apart (the UI reconcile clears it).
                    SessionResult::ActionRequired {
                        code: "index-pending",
                        data: Some(path.display().to_string()),
                    }
                } else {
                    SessionResult::Error {
                        message: failure.to_string(),
                    }
                }
            }
            crate::actor::VaultActorResp::Error(message) => SessionResult::Error {
                message: message.clone(),
            },
            _ => SessionResult::Error {
                message: "save worker returned an invalid response".into(),
            },
        }
    }
}
