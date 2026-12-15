use super::*;

impl Session {
    /// Startup recovery of durable replacement jobs (RFC-0006 D-11/§6.4):
    /// classify intents against durable disk hashes; never auto-continue
    /// untouched items. Jobs whose authenticated log cannot be verified are
    /// quarantined (inspection only), never guessed or silently discarded.
    pub(super) fn recover_replace_jobs(&self) {
        let store = crate::replace::ReplaceStore::new(&self.identity.root);
        let io = crate::replace::ActorOpStoreIo::new(self.actor.clone());
        let Ok(Some(dirs)) = io.list_dir(store.base()) else {
            return;
        };
        let Ok(key) = self.operation_key() else {
            return;
        };
        for dir in dirs {
            if dir.len() != 32 || !dir.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            let job_dir = store.base().join(&dir);
            let Some(selection_bytes) = io.read(&job_dir.join("selection.bin")).ok().flatten()
            else {
                continue; // sealed previews without an apply have no selection
            };
            if selection_bytes.len() < 8 || (selection_bytes.len() - 8) % 8 != 0 {
                continue;
            }
            let selection_count =
                u64::from_le_bytes(selection_bytes[..8].try_into().expect("8 bytes"));
            let mut selected_ids = Vec::new();
            for chunk in selection_bytes[8..].as_chunks::<8>().0 {
                selected_ids.push(u64::from_le_bytes(*chunk));
            }
            if u64::try_from(selected_ids.len()).unwrap_or(u64::MAX) != selection_count {
                continue;
            }
            let Ok(Some(manifest)) = store.read_manifest(&io, &dir) else {
                continue;
            };
            let Ok(log) =
                crate::replace::JobLog::open(Box::new(io.clone()), &store, &dir, key.clone())
            else {
                // Corrupt/unknown logs quarantine the operation: leave it
                // out of the resumable set (inspection-only via doctor).
                continue;
            };
            let mut record_effects: std::collections::HashMap<u64, crate::replace::ItemEffect> =
                std::collections::HashMap::new();
            let mut saw_revert = false;
            {
                let records = log.records().ok();
                if let Some(records) = records {
                    for record in records {
                        match record.action {
                            crate::replace::ItemAction::Outcome { outcome } => {
                                let effect = match outcome {
                                    crate::replace::PersistedItemOutcome::Saved => {
                                        crate::replace::ItemEffect::Saved
                                    }
                                    crate::replace::PersistedItemOutcome::IndexPending => {
                                        crate::replace::ItemEffect::IndexPending
                                    }
                                    crate::replace::PersistedItemOutcome::AppliedConflict => {
                                        crate::replace::ItemEffect::AppliedConflict
                                    }
                                    crate::replace::PersistedItemOutcome::AppliedDraft => {
                                        crate::replace::ItemEffect::AppliedDraft
                                    }
                                    crate::replace::PersistedItemOutcome::Stale => {
                                        crate::replace::ItemEffect::Stale
                                    }
                                    crate::replace::PersistedItemOutcome::Busy => {
                                        crate::replace::ItemEffect::Busy
                                    }
                                    crate::replace::PersistedItemOutcome::Denied => {
                                        crate::replace::ItemEffect::Unsupported
                                    }
                                    crate::replace::PersistedItemOutcome::NeedsRecovery => {
                                        crate::replace::ItemEffect::NeedsRecovery
                                    }
                                    crate::replace::PersistedItemOutcome::SatisfiedUnattributed => {
                                        crate::replace::ItemEffect::SatisfiedUnattributed
                                    }
                                };
                                record_effects.insert(record.item_id, effect);
                            }
                            crate::replace::ItemAction::RevertOutcome { outcome } => {
                                saw_revert = true;
                                let effect = match outcome {
                                    crate::replace::PersistedRevertOutcome::Reverted => {
                                        crate::replace::ItemEffect::Reverted
                                    }
                                    crate::replace::PersistedRevertOutcome::RevertedDraft => {
                                        crate::replace::ItemEffect::RevertedDraft
                                    }
                                    crate::replace::PersistedRevertOutcome::Stale => {
                                        crate::replace::ItemEffect::Stale
                                    }
                                    crate::replace::PersistedRevertOutcome::NeedsRecovery => {
                                        crate::replace::ItemEffect::NeedsRecovery
                                    }
                                };
                                record_effects.insert(record.item_id, effect);
                            }
                            _ => {}
                        }
                    }
                }
            }
            let draft_state =
                crate::replace::read_draft_state(&io, &store, &dir).unwrap_or_default();
            let mut items: Vec<crate::replace::JobItem> = Vec::new();
            for note in &manifest.notes {
                if !selected_ids.contains(&note.item_id) {
                    continue;
                }
                let effect = match record_effects.get(&note.item_id) {
                    Some(effect) => Some(*effect),
                    None => {
                        if note.source_kind == crate::replace::SourceKind::Draft {
                            // Draft classification (S09/D-11): the recovery
                            // checkpoint is the marker. Recorded text equal
                            // to the after-payload = satisfied (never
                            // re-applied); equal to the before-payload =
                            // not started; otherwise divergence.
                            let note_key = crate::session::native_note_key(
                                &self.identity.root.join(&note.path),
                                &self.identity.root,
                            );
                            let recovery = self.recovery_writer.as_ref().and_then(|writer| {
                                writer.lock_recovering().read_for_note_key(&note_key)
                            });
                            match recovery {
                                Some(file) => {
                                    let after_text = store
                                        .read_payload(&io, &dir, &note.after)
                                        .ok()
                                        .flatten()
                                        .and_then(|bytes| {
                                            flavite_syntax::text::TextSnapshot::new(&bytes).ok()
                                        })
                                        .map(|snapshot| snapshot.text().to_owned());
                                    let before_text = store
                                        .read_payload(&io, &dir, &note.before)
                                        .ok()
                                        .flatten()
                                        .and_then(|bytes| {
                                            flavite_syntax::text::TextSnapshot::new(&bytes).ok()
                                        })
                                        .map(|snapshot| snapshot.text().to_owned());
                                    match after_text {
                                        Some(after) if file.text == after => {
                                            Some(crate::replace::ItemEffect::SatisfiedUnattributed)
                                        }
                                        _ if before_text.as_deref() == Some(file.text.as_str()) => {
                                            None
                                        }
                                        _ => Some(crate::replace::ItemEffect::NeedsRecovery),
                                    }
                                }
                                None => None,
                            }
                        } else {
                            // Classify against durable disk hashes (D-11):
                            // before-hash = not yet applied; after-hash =
                            // satisfied (never overwritten again); neither =
                            // divergence.
                            let full = self.identity.root.join(&note.path);
                            let current = self
                                .actor
                                .read_bounded(full, flavite_index::MAX_NOTE_BYTES as u64);
                            match current {
                                Ok(Some(bytes)) => {
                                    let hash = hex::encode(blake3::hash(&bytes).as_bytes());
                                    if hash == note.disk_hash {
                                        None
                                    } else if hash == note.after.hash {
                                        Some(crate::replace::ItemEffect::SatisfiedUnattributed)
                                    } else {
                                        Some(crate::replace::ItemEffect::NeedsRecovery)
                                    }
                                }
                                Ok(None) => Some(crate::replace::ItemEffect::Stale),
                                Err(_) => Some(crate::replace::ItemEffect::NeedsRecovery),
                            }
                        }
                    }
                };
                let mut record = note.clone();
                if let Some(applied) = record.draft_lineage.as_mut()
                    && let Some(revision) = draft_state.get(&note.item_id).copied()
                {
                    applied.applied_revision = Some(revision);
                }
                items.push(crate::replace::JobItem { record, effect });
            }
            let mut phase = crate::replace::JobPhase::Paused;
            for record in log.records().ok().into_iter().flatten() {
                if let crate::replace::ItemAction::JobTerminal { phase: phase_label } =
                    record.action
                {
                    phase = match phase_label.as_str() {
                        "completed" => crate::replace::JobPhase::Completed,
                        "partial" => crate::replace::JobPhase::Partial,
                        "cancelled" => crate::replace::JobPhase::Cancelled,
                        "paused" => crate::replace::JobPhase::Paused,
                        "needs-recovery" => crate::replace::JobPhase::NeedsRecovery,
                        _ => crate::replace::JobPhase::NeedsRecovery,
                    };
                }
            }
            if phase == crate::replace::JobPhase::Paused
                && items.iter().any(|item| {
                    matches!(item.effect, Some(crate::replace::ItemEffect::NeedsRecovery))
                })
            {
                phase = crate::replace::JobPhase::NeedsRecovery;
            }
            let totals = crate::replace::JobTotals::from_items(&items);
            let state = Arc::new(Mutex::new(JobState {
                phase,
                mode: if saw_revert {
                    JobMode::Revert
                } else {
                    JobMode::Apply
                },
                items,
                totals,
            }));
            let job_id = match u128::from_str_radix(&dir, 16) {
                Ok(id) => id,
                Err(_) => continue,
            };
            self.replace_jobs_map.lock_recovering().insert(
                job_id,
                JobEntry {
                    state,
                    cancel: Arc::new(AtomicBool::new(false)),
                    preview_id: 0,
                    selection_revision: 0,
                    idempotency_key: None,
                },
            );
        }
    }

    /// Whether a source path is leased by a replacement job (RFC-0006
    /// D-10: input to a leased note is refused, never buffered/replayed).
    pub(super) fn leased_by_replace(&self, path: &Path) -> bool {
        let relative = path.strip_prefix(&self.identity.root).unwrap_or(path);
        let key = relative.as_os_str().as_encoded_bytes();
        self.leases
            .is_leased_by(key, crate::source_leases::LeaseOwner::Replace)
    }

    /// Typed D-10 refusal for a source whose durable replacement lease is
    /// live: input is refused with "Replacement in progress", never
    /// buffered for replay after the lease.
    pub(super) fn replacement_in_progress(&self) -> SessionResult {
        SessionResult::ActionRequired {
            code: "replacement-in-progress",
            data: None,
        }
    }

    /// Shared admission guard: at most [`REPLACE_QUEUE_MAX`] replace jobs
    /// may be queued before explicit Busy (NFR-10).
    pub(super) fn replace_queue_full(&self) -> bool {
        self.replace_queue
            .as_ref()
            .is_some_and(|queue| queue.len() >= REPLACE_QUEUE_MAX)
    }

    /// Reclaim expired source sessions on access.
    pub(super) fn sweep_source_sessions(&self) {
        let now = crate::replace::preview::unix_ms_now();
        let expired = {
            let mut finders = self.finders.lock_recovering();
            let expired: Vec<_> = finders
                .iter()
                .filter(|(_, entry)| entry.expires_at_unix_ms <= now)
                .map(|(&id, _)| id)
                .collect();
            for id in &expired {
                finders.remove(id);
            }
            expired
        };
        for id in expired {
            crate::replace::preview::cleanup_find(
                &self.identity.root,
                &hex::encode(id.to_be_bytes()),
                &crate::replace::ActorOpStoreIo::new(self.actor.clone()),
            );
        }
        let expired = {
            let previews = self.previews.lock_recovering();
            previews
                .iter()
                .filter(|(_, entry)| entry.expires_at_unix_ms <= now)
                .map(|(&id, _)| id)
                .collect::<Vec<_>>()
        };
        for id in expired {
            let _ = self.replace_preview_close(id);
        }
    }

    /// Admit one vault source find (S07): read-only, frozen scope, exact
    /// per-note matches on a bounded worker. Read-only; no plan slot.
    pub(super) fn source_find_start(
        &self,
        request_id: u64,
        request: crate::replace::preview::SourceFindRequest,
    ) -> SessionResult {
        if request.query.is_empty()
            && request.mode == flavite_text_search::matcher::MatchMode::Literal
        {
            return SessionResult::Error {
                message: crate::text_edit::IDLE_QUERY.to_owned(),
            };
        }
        self.sweep_source_sessions();
        if self.finders.lock_recovering().len() >= MAX_LIVE_FINDERS {
            return SessionResult::Busy;
        }
        if self.replace_queue_full() {
            return SessionResult::Busy;
        }
        let finder_id = self.next_finder_id();
        self.pending_replace.lock_recovering().insert(request_id);
        match &self.replace_jobs {
            Some(jobs)
                if jobs
                    .send(ReplaceJob {
                        request_id,
                        work: ReplaceWork::Find { finder_id, request },
                    })
                    .is_ok() =>
            {
                SessionResult::Pending { request_id }
            }
            _ => {
                self.pending_replace.lock_recovering().remove(&request_id);
                SessionResult::Error {
                    message: "source find workers are unavailable".into(),
                }
            }
        }
    }

    /// One continuation page of an open finder (S07). Pages slice the
    /// private spool by (note ordinal, match ordinal); replay is
    /// idempotent and gaps are impossible by construction.
    pub(super) fn source_find_page(
        &self,
        finder_id: u128,
        note_index: u64,
        match_offset: u64,
        page_len: usize,
    ) -> SessionResult {
        self.sweep_source_sessions();
        let entry = {
            let finders = self.finders.lock_recovering();
            finders.get(&finder_id).cloned()
        };
        let Some(entry) = entry else {
            return SessionResult::ActionRequired {
                code: "source-find-expired",
                data: None,
            };
        };
        let page_len = page_len.clamp(1, 200);
        let page = match self.find_page(&entry, note_index, match_offset, page_len) {
            Ok(page) => page,
            Err(message) => {
                return SessionResult::Error { message };
            }
        };
        SessionResult::Success(CommandResult::SourceFindPaged { finder_id, page })
    }

    /// Close a finder and drop its spool (best effort; expiry sweeps any
    /// remainder).
    pub(super) fn source_find_close(&self, finder_id: u128) -> SessionResult {
        let removed = self.finders.lock_recovering().remove(&finder_id);
        if removed.is_some() {
            crate::replace::preview::cleanup_find(
                &self.identity.root,
                &hex::encode(finder_id.to_be_bytes()),
                &crate::replace::ActorOpStoreIo::new(self.actor.clone()),
            );
        }
        SessionResult::Success(CommandResult::SourceFindClosed)
    }

    /// Admit one replacement-preview prepare (S07/S09): full scan and seal
    /// on a bounded worker; nothing is applied. `include_drafts` (S09)
    /// explicitly adds Dirty buffers as draft candidates; conflicted and
    /// orphaned buffers remain excluded until resolved.
    pub(super) fn replace_preview_prepare(
        &self,
        request_id: u64,
        request: crate::replace::preview::PreviewRequest,
    ) -> SessionResult {
        self.sweep_source_sessions();
        if self.previews.lock_recovering().len() >= MAX_LIVE_PREVIEWS {
            return SessionResult::Busy;
        }
        if self.replace_queue_full() {
            return SessionResult::Busy;
        }
        let preview_id = self.next_preview_id();
        self.pending_replace.lock_recovering().insert(request_id);
        match &self.replace_jobs {
            Some(jobs)
                if jobs
                    .send(ReplaceJob {
                        request_id,
                        work: ReplaceWork::Preview {
                            preview_id,
                            request,
                        },
                    })
                    .is_ok() =>
            {
                SessionResult::Pending { request_id }
            }
            _ => {
                self.pending_replace.lock_recovering().remove(&request_id);
                SessionResult::Error {
                    message: "replacement preview workers are unavailable".into(),
                }
            }
        }
    }

    /// Record a selection revision on a sealed preview (S07/D-09): a local
    /// identity, never a mutation grant. Selection never mutates the sealed
    /// plan or any note.
    pub(super) fn replace_select(
        &self,
        preview_id: u128,
        selected: crate::session::ReplaceSelection,
    ) -> SessionResult {
        self.sweep_source_sessions();
        let (revision, digest) = {
            let mut previews = self.previews.lock_recovering();
            let Some(entry) = previews.get_mut(&preview_id) else {
                return SessionResult::ActionRequired {
                    code: "preview-expired",
                    data: None,
                };
            };
            let manifest = entry.manifest.clone();
            let mut selected_ids: Vec<u64> = match selected {
                crate::session::ReplaceSelection::All => manifest
                    .notes
                    .iter()
                    .filter(|n| !n.no_change)
                    .map(|n| n.item_id)
                    .collect(),
                crate::session::ReplaceSelection::None => Vec::new(),
                crate::session::ReplaceSelection::Keys(keys) => {
                    let wanted: std::collections::BTreeSet<&str> =
                        keys.iter().map(String::as_str).collect();
                    let mut ids = Vec::new();
                    for note in &manifest.notes {
                        if note.no_change {
                            continue;
                        }
                        if wanted.contains(note.path_native.as_str()) {
                            ids.push(note.item_id);
                        }
                    }
                    if ids.len() != wanted.len() {
                        return SessionResult::Error {
                            message: "selection names a note outside this preview".into(),
                        };
                    }
                    ids
                }
            };
            selected_ids.sort_unstable();
            selected_ids.dedup();
            entry.selected_ids = selected_ids.clone();
            entry.selection_revision = entry.selection_revision.saturating_add(1);
            let revision = entry.selection_revision;
            let digest =
                crate::replace::coordinator::selection_digest(preview_id, revision, &selected_ids);
            (revision, digest)
        };
        SessionResult::Success(CommandResult::ReplaceSelected {
            selection_revision: revision,
            selection_digest: digest,
        })
    }

    pub(super) fn replace_preview_close(&self, preview_id: u128) -> SessionResult {
        let removed = self.previews.lock_recovering().remove(&preview_id);
        // Durable jobs retain their sealed objects for resume and revert.
        if removed.is_some()
            && !self
                .replace_jobs_map
                .lock_recovering()
                .contains_key(&preview_id)
        {
            let store = crate::replace::ReplaceStore::new(&self.identity.root);
            let _ = store.remove_job(
                &crate::replace::ActorOpStoreIo::new(self.actor.clone()),
                &hex::encode(preview_id.to_be_bytes()),
            );
        }
        SessionResult::Success(CommandResult::ReplacePreviewClosed)
    }

    /// Inspect sealed payloads on a query worker, outside the driving turn.
    pub fn inspect_replacement(
        &self,
        preview_id: u128,
        item_id: u64,
    ) -> Result<crate::replace::context::ReplacementDiff, String> {
        let manifest = self
            .previews
            .lock_recovering()
            .get(&preview_id)
            .map(|entry| entry.manifest.clone())
            .ok_or("Replacement preview expired; prepare it again")?;
        if manifest.expires_at_unix_ms < crate::replace::preview::unix_ms_now() {
            return Err("Replacement preview expired; prepare it again".into());
        }
        let note = manifest
            .notes
            .iter()
            .find(|note| note.item_id == item_id)
            .ok_or("Note is outside this preview")?;
        let store = crate::replace::ReplaceStore::new(&self.identity.root);
        let io = crate::replace::ActorOpStoreIo::new(self.actor.clone());
        let encoding = flavite_encoding::FileEncoding::from_code(&note.format.encoding)
            .ok_or("Invalid preview encoding")?;
        let format = flavite_encoding::SourceFormat::new(encoding, note.format.bom)
            .map_err(|e| e.to_string())?;
        let read = |reference| -> Result<String, String> {
            let bytes = store
                .read_payload(&io, &manifest.job_id, reference)
                .map_err(|e| e.to_string())?
                .ok_or("Preview payload is missing")?;
            flavite_syntax::text::TextSnapshot::with_policy(
                &bytes,
                flavite_encoding::DecodePolicy::Explicit(format),
            )
            .map(|snapshot| snapshot.text().to_owned())
            .map_err(|e| e.to_string())
        };
        Ok(crate::replace::context::diff(
            &read(&note.before)?,
            &read(&note.after)?,
        ))
    }

    /// Report the current status of a sealed preview (S07).
    pub(super) fn replace_status(&self, preview_id: u128) -> SessionResult {
        self.sweep_source_sessions();
        let entry = {
            let previews = self.previews.lock_recovering();
            previews
                .get(&preview_id)
                .map(|entry| entry.manifest.clone())
        };
        let Some(manifest) = entry else {
            return SessionResult::ActionRequired {
                code: "preview-expired",
                data: None,
            };
        };
        SessionResult::Success(CommandResult::ReplaceStatus {
            preview_id,
            manifest,
        })
    }

    /// Admit a durable replacement apply (RFC-0006 S08/D-10).
    ///
    /// The first Apply freezes the selection revision; a different revision
    /// is `SelectionLocked`. One active apply runs per vault; further
    /// admissions are Busy. The job is persisted (selection file + sealed
    /// manifest) before the worker starts.
    #[allow(clippy::too_many_lines)]
    pub(super) fn replace_apply(
        &self,
        request_id: u64,
        preview_id: u128,
        selection_revision: u64,
        idempotency_key: u128,
    ) -> SessionResult {
        self.sweep_source_sessions();
        if self.active_apply.lock_recovering().is_some() {
            return SessionResult::Busy;
        }
        // The operation key must be usable BEFORE any job start.
        let key = match self.operation_key() {
            Ok(key) => key,
            Err(message) => {
                return SessionResult::ActionRequired {
                    code: "replacement-key-unavailable",
                    data: Some(message),
                };
            }
        };
        let preview = {
            let previews = self.previews.lock_recovering();
            previews.get(&preview_id).map(|entry| {
                (
                    entry.manifest.clone(),
                    entry.selected_ids.clone(),
                    entry.selection_revision,
                )
            })
        };
        let Some((manifest, selected_ids, current_revision)) = preview else {
            return SessionResult::ActionRequired {
                code: "preview-expired",
                data: None,
            };
        };
        if current_revision == 0 {
            return SessionResult::Error {
                message: "select notes before applying".into(),
            };
        }
        if selection_revision != current_revision {
            return SessionResult::Error {
                message: "selection locked: the preview has a newer selection revision".into(),
            };
        }
        if selected_ids.is_empty() {
            return SessionResult::Error {
                message: "the selection names no notes".into(),
            };
        }
        // Idempotent replay: an existing completed job for the same frozen
        // selection returns its receipt; a live one is Busy.
        {
            let jobs = self.replace_jobs_map.lock_recovering();
            if let Some((existing_id, entry)) = jobs.iter().find(|(_, entry)| {
                entry.preview_id == preview_id && entry.selection_revision == selection_revision
            }) {
                let state = entry.state.lock_recovering();
                return match state.phase {
                    // A finished run replays its recorded receipt (D-11:
                    // repeated Apply requests return the same receipt);
                    // NeedsRecovery's recorded state IS its receipt.
                    crate::replace::JobPhase::Completed
                    | crate::replace::JobPhase::Partial
                    | crate::replace::JobPhase::Cancelled
                    | crate::replace::JobPhase::NeedsRecovery => {
                        SessionResult::Success(CommandResult::ReplaceJobFinished {
                            job_id: *existing_id,
                            phase: state.phase,
                            totals: state.totals.clone(),
                        })
                    }
                    // A live run or a paused job awaiting explicit Resume is
                    // busy, not a receipt.
                    crate::replace::JobPhase::Ready
                    | crate::replace::JobPhase::Applying
                    | crate::replace::JobPhase::Paused => SessionResult::Busy,
                };
            }
        }
        if self.replace_queue_full() {
            return SessionResult::Busy;
        }
        // The job reuses the preview id: payload objects and the sealed
        // manifest already live under this job dir (content-addressed), so
        // Apply references the same store objects.
        let job_id = preview_id;
        let job_hex = hex::encode(job_id.to_be_bytes());
        // Persist the frozen selection under the job dir before starting.
        let store = crate::replace::ReplaceStore::new(&self.identity.root);
        let io = crate::replace::ActorOpStoreIo::new(self.actor.clone());
        if let Err(message) =
            crate::replace::coordinator::write_selection(&io, &store, &job_hex, &selected_ids)
        {
            return SessionResult::Error { message };
        }
        // Stamp the frozen selection onto the sealed manifest (D-09/§6.4):
        // after restart a resumed job can prove the on-disk selection
        // matches the revision the caller authorized.
        let selection_digest =
            crate::replace::coordinator::selection_digest(job_id, current_revision, &selected_ids);
        if let Err(error) =
            store.stamp_selection(&io, &job_hex, current_revision, &selection_digest)
        {
            return SessionResult::Error {
                message: error.to_string(),
            };
        }
        let selected_set: std::collections::BTreeSet<u64> = selected_ids.iter().copied().collect();
        let items: Vec<crate::replace::JobItem> = manifest
            .notes
            .iter()
            .filter(|note| !note.no_change && selected_set.contains(&note.item_id))
            .map(|note| crate::replace::JobItem {
                record: note.clone(),
                effect: None,
            })
            .collect();
        let state = Arc::new(Mutex::new(JobState {
            phase: crate::replace::JobPhase::Applying,
            mode: JobMode::Apply,
            items,
            totals: crate::replace::JobTotals::default(),
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = self.coordinator_ctx();
        self.pending_replace.lock_recovering().insert(request_id);
        let admitted = self.replace_jobs.as_ref().is_some_and(|jobs| {
            jobs.send(ReplaceJob {
                request_id,
                work: ReplaceWork::Apply {
                    job_id,
                    ctx,
                    key,
                    store,
                    state: Arc::clone(&state),
                    cancel: Arc::clone(&cancel),
                },
            })
            .is_ok()
        });
        if !admitted {
            self.pending_replace.lock_recovering().remove(&request_id);
            return SessionResult::Error {
                message: "replacement apply workers are unavailable".into(),
            };
        }
        self.replace_jobs_map.lock_recovering().insert(
            job_id,
            JobEntry {
                state,
                cancel,
                preview_id,
                selection_revision,
                idempotency_key: Some(idempotency_key),
            },
        );
        *self.active_apply.lock_recovering() = Some(job_id);
        SessionResult::Pending { request_id }
    }

    /// Cancel a durable job: stop admission of the next item; an item past
    /// its durable intent point finishes. Idempotent.
    pub(super) fn replace_cancel(&self, job_id: u128) -> SessionResult {
        let mut jobs = self.replace_jobs_map.lock_recovering();
        let Some(entry) = jobs.get_mut(&job_id) else {
            return SessionResult::ActionRequired {
                code: "job-unknown",
                data: None,
            };
        };
        let phase = entry.state.lock_recovering().phase;
        if matches!(
            phase,
            crate::replace::JobPhase::Completed
                | crate::replace::JobPhase::Cancelled
                | crate::replace::JobPhase::NeedsRecovery
        ) {
            return SessionResult::Success(CommandResult::ReplaceCancelled { job_id });
        }
        entry.cancel.store(true, Ordering::Relaxed);
        SessionResult::Success(CommandResult::ReplaceCancelled { job_id })
    }

    /// Explicitly resume a paused/partial/cancelled job. Untouched items run
    /// with their unchanged guards; a fresh grant is rechecked per item.
    /// Idempotent within the session.
    pub(super) fn replace_resume(
        &self,
        request_id: u64,
        job_id: u128,
        idempotency_key: u128,
    ) -> SessionResult {
        self.sweep_source_sessions();
        if self.active_apply.lock_recovering().is_some() {
            return SessionResult::Busy;
        }
        let entry = {
            let jobs = self.replace_jobs_map.lock_recovering();
            jobs.get(&job_id).map(|entry| {
                (
                    Arc::clone(&entry.state),
                    Arc::clone(&entry.cancel),
                    entry.selection_revision,
                )
            })
        };
        let Some((state, cancel, _revision)) = entry else {
            return SessionResult::ActionRequired {
                code: "job-unknown",
                data: None,
            };
        };
        let phase = state.lock_recovering().phase;
        if matches!(phase, crate::replace::JobPhase::Completed) {
            return SessionResult::Success(CommandResult::ReplaceJobFinished {
                job_id,
                phase,
                totals: state.lock_recovering().totals.clone(),
            });
        }
        // A NeedsRecovery job is crossable by an explicit Resume (§6.4:
        // NeedsRecovery --inspect--> Paused | Partial). The coordinator
        // reconciles every nonterminal item through the guarded apply —
        // before-hash guard plus after-hash satisfaction — so nothing is
        // recomputed against changed content and no uncertain overwrite is
        // repeated. Unverifiable authorization still fails at the first
        // authenticated append, BEFORE any effect (§6.9).
        let key = match self.operation_key() {
            Ok(key) => key,
            Err(message) => {
                return SessionResult::ActionRequired {
                    code: "replacement-key-unavailable",
                    data: Some(message),
                };
            }
        };
        let mode = state.lock_recovering().mode;
        let prior_phase = state.lock_recovering().phase;
        let state_for_restore = Arc::clone(&state);
        state.lock_recovering().phase = crate::replace::JobPhase::Applying;
        cancel.store(false, Ordering::Relaxed);
        let store = crate::replace::ReplaceStore::new(&self.identity.root);
        let ctx = self.coordinator_ctx();
        self.pending_replace.lock_recovering().insert(request_id);
        let work = match mode {
            JobMode::Revert => ReplaceWork::Revert {
                job_id,
                ctx,
                key,
                store,
                state,
                cancel,
            },
            JobMode::Apply => ReplaceWork::Apply {
                job_id,
                ctx,
                key,
                store,
                state,
                cancel,
            },
        };
        let admitted = self
            .replace_jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(ReplaceJob { request_id, work }).is_ok());
        if !admitted {
            // The phase was set optimistically before admission; restore it
            // so status does not report a phantom running job.
            state_for_restore.lock_recovering().phase = prior_phase;
            self.pending_replace.lock_recovering().remove(&request_id);
            return SessionResult::Error {
                message: "replacement apply workers are unavailable".into(),
            };
        }
        if let Some(entry) = self.replace_jobs_map.lock_recovering().get_mut(&job_id) {
            entry.idempotency_key = Some(idempotency_key);
        }
        *self.active_apply.lock_recovering() = Some(job_id);
        SessionResult::Pending { request_id }
    }

    /// Start a guarded Revert action epoch (RFC-0006 S09/D-11). Eligible
    /// items are those with a durable applied outcome (Saved/IndexPending/
    /// AppliedConflict/SatisfiedUnattributed/AppliedDraft); unapplied items
    /// are left untouched. Guards are rechecked per item on the worker: a
    /// later edit/rename/external write skips that note (Stale) and offers
    /// compare/manual recovery. Idempotent within the session.
    pub(super) fn replace_revert(
        &self,
        request_id: u64,
        job_id: u128,
        idempotency_key: u128,
    ) -> SessionResult {
        self.sweep_source_sessions();
        if self.active_apply.lock_recovering().is_some() {
            return SessionResult::Busy;
        }
        let entry = {
            let jobs = self.replace_jobs_map.lock_recovering();
            jobs.get(&job_id).map(|entry| {
                (
                    Arc::clone(&entry.state),
                    Arc::clone(&entry.cancel),
                    entry.selection_revision,
                )
            })
        };
        let Some((state, cancel, _revision)) = entry else {
            return SessionResult::ActionRequired {
                code: "job-unknown",
                data: None,
            };
        };
        {
            let guard = state.lock_recovering();
            if matches!(
                guard.phase,
                crate::replace::JobPhase::Applying | crate::replace::JobPhase::Ready
            ) {
                return SessionResult::Busy;
            }
            if guard.mode == JobMode::Revert
                && matches!(
                    guard.phase,
                    crate::replace::JobPhase::Completed
                        | crate::replace::JobPhase::Partial
                        | crate::replace::JobPhase::Cancelled
                )
            {
                // Idempotent replay of an already-run revert epoch.
                return SessionResult::Success(CommandResult::ReplaceJobFinished {
                    job_id,
                    phase: guard.phase,
                    totals: guard.totals.clone(),
                });
            }
        }
        let key = match self.operation_key() {
            Ok(key) => key,
            Err(message) => {
                return SessionResult::ActionRequired {
                    code: "replacement-key-unavailable",
                    data: Some(message),
                };
            }
        };
        state.lock_recovering().mode = JobMode::Revert;
        let prior_phase = state.lock_recovering().phase;
        let state_for_restore = Arc::clone(&state);
        state.lock_recovering().phase = crate::replace::JobPhase::Applying;
        cancel.store(false, Ordering::Relaxed);
        let store = crate::replace::ReplaceStore::new(&self.identity.root);
        let ctx = self.coordinator_ctx();
        self.pending_replace.lock_recovering().insert(request_id);
        let admitted = self.replace_jobs.as_ref().is_some_and(|jobs| {
            jobs.send(ReplaceJob {
                request_id,
                work: ReplaceWork::Revert {
                    job_id,
                    ctx,
                    key,
                    store,
                    state,
                    cancel,
                },
            })
            .is_ok()
        });
        if !admitted {
            // Restore the pre-admission phase: no phantom running job.
            state_for_restore.lock_recovering().phase = prior_phase;
            self.pending_replace.lock_recovering().remove(&request_id);
            return SessionResult::Error {
                message: "replacement revert workers are unavailable".into(),
            };
        }
        if let Some(entry) = self.replace_jobs_map.lock_recovering().get_mut(&job_id) {
            entry.idempotency_key = Some(idempotency_key);
        }
        *self.active_apply.lock_recovering() = Some(job_id);
        SessionResult::Pending { request_id }
    }

    /// Current durable job status.
    pub(super) fn replace_job_status(&self, job_id: u128) -> SessionResult {
        let entry = self
            .replace_jobs_map
            .lock_recovering()
            .get(&job_id)
            .map(|entry| {
                let state = entry.state.lock_recovering();
                (
                    state.phase,
                    state.totals.clone(),
                    entry.selection_revision,
                    u64::try_from(state.items.len()).unwrap_or(u64::MAX),
                )
            });
        let Some((phase, totals, selection_revision, selected_items)) = entry else {
            return SessionResult::ActionRequired {
                code: "job-unknown",
                data: None,
            };
        };
        SessionResult::Success(CommandResult::ReplaceJobStatus {
            job_id,
            phase,
            totals,
            selection_revision,
            selected_items,
        })
    }

    /// Build one page of a finder session from the spool.
    pub(super) fn find_page(
        &self,
        entry: &SourceFinderEntry,
        note_index: u64,
        match_offset: u64,
        page_len: usize,
    ) -> Result<SourceFindPageData, String> {
        let io = crate::replace::ActorOpStoreIo::new(self.actor.clone());
        let base = crate::replace::preview::source_find_base(&self.identity.root)
            .join(hex::encode(entry.id.to_be_bytes()))
            .join("spans");
        let mut rows = Vec::new();
        let mut collected = 0usize;
        let mut cursor_note = note_index;
        let mut cursor_match = match_offset;
        let start = entry
            .notes
            .iter()
            .position(|n| n.ordinal >= cursor_note)
            .unwrap_or(entry.notes.len());
        for record in &entry.notes[start..] {
            if collected >= page_len {
                break;
            }
            let bytes = io
                .read(&base.join(&record.spans_file))?
                .ok_or_else(|| "find spool file is missing".to_owned())?;
            if bytes.len() < 8 || (bytes.len() - 8) % 16 != 0 {
                return Err("find spool file is corrupt".to_owned());
            }
            let total = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
            if ((bytes.len() - 8) / 16) as u64 != total {
                return Err("find spool count mismatch".to_owned());
            }
            if cursor_match >= total {
                cursor_note = record.ordinal + 1;
                cursor_match = 0;
                continue;
            }
            let remaining = (page_len - collected) as u64;
            let take = (total - cursor_match).min(remaining) as usize;
            let mut matches = Vec::with_capacity(take);
            for chunk in bytes[8..]
                .as_chunks::<16>()
                .0
                .iter()
                .skip(cursor_match as usize)
                .take(take)
            {
                let start = u64::from_le_bytes(chunk[..8].try_into().expect("8 bytes"));
                let end = u64::from_le_bytes(chunk[8..].try_into().expect("8 bytes"));
                matches.push((start, end));
            }
            let frozen = io
                .read_capped(
                    &base.join(format!("{}.text", record.spans_file)),
                    (flavite_index::MAX_NOTE_BYTES as u64).saturating_mul(4),
                )?
                .ok_or("Find source snapshot is missing")?;
            if blake3::hash(&frozen).to_hex().as_str() != record.content_hash {
                return Err("Find source snapshot checksum mismatch".into());
            }
            let frozen = std::str::from_utf8(&frozen).map_err(|_| "Find snapshot is not UTF-8")?;
            let contexts = crate::replace::context::excerpts(frozen, &matches)?;
            rows.push(MatchRow {
                content_hash: record.content_hash.clone(),
                source_kind: record.source_kind,
                contexts,
                ordinal: record.ordinal,
                path: record.path.clone(),
                title: record.title.clone(),
                note_matches: record.match_count,
                matches,
            });
            collected += take;
            cursor_match += take as u64;
            if cursor_match >= total {
                cursor_note = record.ordinal + 1;
                cursor_match = 0;
            }
        }
        let next_note_index = if collected >= page_len {
            if cursor_match > 0 {
                Some(cursor_note)
            } else {
                entry
                    .notes
                    .iter()
                    .find(|n| n.ordinal >= cursor_note)
                    .map(|n| n.ordinal)
            }
        } else {
            None
        };
        Ok(SourceFindPageData {
            note_index,
            note_total: u64::try_from(entry.notes.len()).unwrap_or(u64::MAX),
            match_offset,
            rows,
            next_note_index,
            next_match_offset: (cursor_match > 0).then_some(cursor_match),
        })
    }
}
