use super::*;

impl Session {
    /// Close a note.
    /// Create a new empty note file and open it (W10 explicit creation).
    ///
    /// The flight machinery of [`Self::open_note`] is reused with
    /// [`OpenPolicy::CreateNew`]: the collision check and the empty-file
    /// write run on an open worker and the vault actor, never under the
    /// driving turn. Callers correlate the terminal result through the
    /// returned request id.
    pub(super) fn create_note(&self, path: PathBuf) -> SessionResult {
        if self
            .buffer_manager
            .lock_recovering()
            .get_buffer(&path)
            .is_some()
        {
            return SessionResult::Error {
                message: format!("note already exists: {}", path.display()),
            };
        }
        // Path validation: the note must live inside this vault and carry
        // no traversal or separator tricks. Absolute paths within the root
        // are canonicalized to vault-relative, matching `note.open`.
        let relative = match path.strip_prefix(&self.identity.root) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => {
                return SessionResult::Error {
                    message: "note path is outside this vault".into(),
                };
            }
        };
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return SessionResult::Error {
                message: "Invalid vault path".into(),
            };
        }
        // The buffer key keeps the caller's exact path form (absolute),
        // matching `note.open`.
        self.open_note_inner(path, OpenPolicy::CreateNew)
    }

    /// The one core close policy (W12 consolidation): a pending save
    /// flight refuses every close; a dirty buffer refuses a plain close
    /// but may close while retaining a durable recovery snapshot that
    /// provably covers its current revision and bytes.
    pub(super) fn close_note(&self, path: PathBuf, retain_recovery: bool) -> SessionResult {
        // Closing a leased draft without keeping its recovery would destroy
        // the evidence a running job pinned (D-10); a retained close stays
        // available for inspection paths.
        if !retain_recovery && self.leased_by_replace(&path) {
            return self.replacement_in_progress();
        }
        // Get buffer ID
        let buffer_id = {
            self.buffer_manager
                .lock_recovering()
                .get_buffer(&path)
                .map(|buffer| buffer.buffer_id())
        };

        if let Some(_buffer_id) = buffer_id {
            if self
                .save_flights
                .lock_recovering()
                .contains_key(&_buffer_id.as_u64())
            {
                return SessionResult::ActionRequired {
                    code: "save-pending",
                    data: Some(path.display().to_string()),
                };
            }
            let unsaved = self
                .buffer_manager
                .lock_recovering()
                .get_buffer_by_id(_buffer_id)
                .is_some_and(|buffer| buffer.is_dirty() || buffer.needs_resolution());
            if unsaved {
                if !retain_recovery {
                    return SessionResult::ActionRequired {
                        code: "dirty-buffer-close",
                        data: Some(path.display().to_string()),
                    };
                }
                // The receipt must provably cover the buffer being dropped:
                // durable snapshot, revision-bound, hash-verified.
                if let Err(message) = self.flush_recovery_note(&path) {
                    return SessionResult::Error { message };
                }
            }
            // Close the buffer. The recovery file is intentionally not
            // deleted here: retain-recovery means the snapshot outlives
            // the buffer and is offered again on reopen.
            let mut buffer_manager = self.buffer_manager.lock_recovering();
            buffer_manager.close_note(&path);
            drop(buffer_manager);
            self.shared_snapshots.lock_recovering().remove(&_buffer_id);

            self.absent_on_open.lock_recovering().remove(&path);
            // The buffer's journal memo dies with the buffer (C1): a
            // re-opened buffer (new id) starts cold, and the close tier
            // keeps total memo memory bounded by open buffers.
            self.journal_memos.lock_recovering().remove(&_buffer_id);
            // E-5: tickets issued for the closed buffer identity are dead —
            // drop pending activations and retire their sequences so a late
            // or replayed ticket refuses instead of admitting.
            self.editor_operations
                .lock_recovering()
                .close_buffer(_buffer_id.as_u64());
            self.editor_movements.lock_recovering().remove(&_buffer_id);

            SessionResult::Success(CommandResult::NoteClosed)
        } else {
            SessionResult::Error {
                message: format!("Buffer not found: {}", path.display()),
            }
        }
    }

    /// Durably checkpoint one buffer's recovery snapshot and verify the
    /// receipt covers the current revision and content (W12). Returns the
    /// revision-bound receipt.
    pub(super) fn flush_recovery_note(&self, path: &PathBuf) -> Result<CommandResult, String> {
        let (key, base, snapshot, revision) = {
            let manager = self.buffer_manager.lock_recovering();
            let Some(buffer) = manager.get_buffer(path) else {
                return Err(format!("Buffer not found: {}", path.display()));
            };
            if !buffer.is_dirty() && !buffer.needs_resolution() {
                return Err(format!(
                    "Buffer has no unsaved changes to retain: {}",
                    path.display()
                ));
            }
            (
                native_note_key(path, &self.identity.root),
                buffer.base_bytes().to_vec(),
                flavite_buffer::recovery::RecoveryFile::from_buffer(buffer, 0, false),
                buffer.revision(),
            )
        };
        let Some(writer) = &self.recovery_writer else {
            return Err("local recovery storage is unavailable".into());
        };
        self.actor
            .pin_merge_base(key.clone(), base)
            .map_err(|error| format!("could not persist recovery merge base: {error}"))?;
        // `None` means an equally-covering snapshot is already durable;
        // the read-back verification below is the receipt check either way.
        let _ = writer.lock_recovering().write_snapshot_now(&key, snapshot);
        let stored = writer
            .lock_recovering()
            .read_for_note_key(&key)
            .ok_or_else(|| "no durable recovery snapshot exists for this buffer".to_owned())?;
        if stored.header.revision < revision {
            return Err(format!(
                "durable recovery snapshot covers revision {} but the buffer is at {}",
                stored.header.revision.as_u64(),
                revision.as_u64()
            ));
        }
        let hash = {
            let manager = self.buffer_manager.lock_recovering();
            manager
                .get_buffer(path)
                .map(|buffer| buffer.content_hash())
                .ok_or_else(|| format!("Buffer not found: {}", path.display()))?
        };
        if !stored.matches_hash(hash) {
            return Err("durable recovery snapshot does not match the buffer content".into());
        }
        Ok(CommandResult::RecoveryFlushed {
            buffer_id: stored.header.buffer_id,
            revision: stored.header.revision,
            hash: stored.content_hash,
        })
    }

    /// Explicit discard (W12): snapshot the unsaved edits into local
    /// history, drop the retained recovery copy of the same edits, and
    /// reload the buffer from disk as one guarded destructive action.
    pub(super) fn discard_edits(&self, path: PathBuf) -> SessionResult {
        if self.leased_by_replace(&path) {
            return self.replacement_in_progress();
        }
        let Some(buffer_id) = self.get_buffer_id(&path) else {
            return SessionResult::Error {
                message: "Buffer not found".into(),
            };
        };
        if self
            .save_flights
            .lock_recovering()
            .contains_key(&buffer_id.as_u64())
        {
            return SessionResult::ActionRequired {
                code: "save-pending",
                data: Some(path.display().to_string()),
            };
        }
        let Some(theirs) = self.actor.read_file(path.clone()).ok().flatten() else {
            return SessionResult::ActionRequired {
                code: "file-deleted",
                data: Some(path.display().to_string()),
            };
        };
        let mine = {
            let manager = self.buffer_manager.lock_recovering();
            match manager.get_buffer_by_id(buffer_id) {
                Some(buffer) => history_bytes(buffer),
                None => {
                    return SessionResult::Error {
                        message: "Buffer not found".into(),
                    };
                }
            }
        };
        if let Err(error) = self.actor.snapshot_history(
            native_note_key(&path, &self.identity.root),
            mine,
            crate::history::HistoryReason::ConflictResolution,
        ) {
            return SessionResult::Error {
                message: format!("could not snapshot discarded bytes: {error}"),
            };
        }
        {
            let mut manager = self.buffer_manager.lock_recovering();
            match manager
                .get_buffer_by_id_mut(buffer_id)
                .and_then(|buffer| buffer.reload_from_disk(&theirs, DecodePolicy::Auto))
            {
                Some(_) => {}
                None => {
                    // Malformed/undecodable disk bytes are never adopted
                    // silently; the buffer is untouched and the repair is an
                    // explicit encoding choice (§6.10).
                    return self.encoding_choice_required(
                        &path,
                        &ChoiceReason::InvalidInput {
                            kind: crate::encoding::InvalidKind::Other,
                            observed_raw_hash: *blake3::hash(&theirs).as_bytes(),
                        },
                    );
                }
            }
        }
        // The retained recovery copy holds the same discarded edits; keep
        // them from re-appearing as a recovery offer on the next open.
        if let Some(writer) = &self.recovery_writer {
            let key = native_note_key(&path, &self.identity.root);
            writer.lock_recovering().delete_for_note_key(&key);
        }
        SessionResult::Success(CommandResult::EditsDiscarded { buffer_id })
    }

    /// Apply edits to a buffer.
    pub(crate) fn apply_structure_patch(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        op: EditOp,
    ) -> SessionResult {
        let mut manager = self.buffer_manager.lock_recovering();
        let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
            return SessionResult::Error {
                message: "Buffer no longer open".into(),
            };
        };
        if buffer.revision() != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            };
        }
        if !matches!(
            buffer.state(),
            flavite_buffer::state::BufferState::Clean | flavite_buffer::state::BufferState::Dirty
        ) {
            return SessionResult::ActionRequired {
                code: "structure.state",
                data: None,
            };
        }
        buffer.model_mut().seal_undo_group();
        let hint = Some(flavite_syntax::EditRange {
            start: op.range.start.0,
            old_end: op.range.end.0,
            new_end: op.range.start.0 + op.replacement.len(),
        });
        let result = buffer.apply_local_edits(&[op]);
        buffer.model_mut().seal_undo_group();
        match result {
            Some((new_revision, _)) => {
                // RFC-0011 D-11: a structure edit is a single-op transition.
                self.publish_shared_text(buffer, hint);
                SessionResult::Success(CommandResult::EditsApplied {
                    buffer_id,
                    new_revision,
                    movement: None,
                    after_selections: None,
                    unit: None,
                })
            }
            None => SessionResult::Error {
                message: "Invalid structure edit".into(),
            },
        }
    }

    pub(super) fn apply_edits(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        ops: Vec<EditOp>,
        undo_policy: flavite_buffer::undo::UndoPolicy,
        editor: Option<flavite_buffer::history::EditorEdit>,
        unit: Option<flavite_buffer::indent::Unit>,
    ) -> SessionResult {
        // RFC-0008 S1 (FR-10): the session turn phase of the keystroke path.
        // Debug-formatting of buffer/revision only happens when a subscriber
        // is enabled — never on the quiet path.
        let _session_turn =
            tracing::info_span!("edit.session_turn", ?buffer_id, ?revision).entered();
        let mut buffer_manager = self.lock_buffer_manager();
        if let Some(path) = buffer_manager.path_for_id(buffer_id)
            && self.leased_by_replace(path)
        {
            // Every admitted activation reaches a terminal outcome on every
            // return path (E-5/NFR-13): a refusal here must not leak a
            // pending ticket into the per-buffer cap.
            return SessionResult::ActionRequired {
                code: "replacement-in-progress",
                data: Some(path.display().to_string()),
            };
        }

        // Immutable admission: existence, revision, and the app-wide history
        // budget ledger (FEUX-0002 X01 / E-12). The projection is computed
        // before any per-buffer mutation; a refusal names the busiest buffer.
        let Some(buffer) = buffer_manager.get_buffer_by_id(buffer_id) else {
            return SessionResult::Error {
                message: format!("Buffer not found: {:?}", buffer_id),
            };
        };
        if buffer.revision() != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            };
        }
        if ops.is_empty() {
            let (selections, primary) = if let Some(record) = &editor {
                if let Err(error) = record.validate(buffer.text(), buffer.text()) {
                    return SessionResult::Error {
                        message: error.to_string(),
                    };
                }
                (Some(record.after.clone()), Some(record.primary))
            } else {
                (None, None)
            };
            return SessionResult::Success(CommandResult::EditsApplied {
                buffer_id,
                new_revision: revision,
                after_selections: selections.clone(),
                movement: Some(flavite_buffer::history::HistoryMovement {
                    selections,
                    primary,
                    spans: Vec::new(),
                    step_ends: Vec::new(),
                    truncated: false,
                }),
                unit,
            });
        }
        if let Some(projected) = buffer.model().history_projection(&ops, editor.as_ref()) {
            let app_ceiling = self.app_history_budget.load(Ordering::Acquire);
            let mut app_total = 0u64;
            let mut busiest: Option<BufferId> = None;
            let mut peak = 0u64;
            for open in buffer_manager.all_buffers() {
                let bytes = open.model().history_accounted_bytes();
                app_total = app_total.saturating_add(bytes);
                if bytes > peak {
                    peak = bytes;
                    busiest = Some(open.buffer_id());
                }
            }
            if app_total.saturating_add(projected) > app_ceiling {
                return SessionResult::HistoryLimitExceeded {
                    buffer_id,
                    needed: projected,
                    budget: app_ceiling,
                    busiest_buffer: busiest,
                };
            }
        }

        // Apply all edit ops as one authoritative Buffer transition/undo unit.
        let Some(buffer) = buffer_manager.get_buffer_by_id_mut(buffer_id) else {
            return SessionResult::Error {
                message: format!("Buffer not found: {:?}", buffer_id),
            };
        };

        let recorded_after = editor
            .as_ref()
            .map(|editor| (editor.after.clone(), editor.primary));
        let new_revision = if let Some(editor) = editor {
            match buffer.apply_recorded_edits(&ops, undo_policy, editor) {
                Ok(revision) => revision,
                Err(error) => {
                    return match error {
                        flavite_buffer::model::RecordedBatchError::LimitExceeded {
                            needed,
                            budget,
                        } => SessionResult::HistoryLimitExceeded {
                            buffer_id,
                            needed,
                            budget,
                            busiest_buffer: None,
                        },
                        other => SessionResult::Error {
                            message: other.to_string(),
                        },
                    };
                }
            }
        } else {
            match buffer.apply_local_edits_with_policy(&ops, undo_policy) {
                Ok((revision, _)) => revision,
                Err(flavite_buffer::model::BatchError::LimitExceeded { needed, budget }) => {
                    return SessionResult::HistoryLimitExceeded {
                        buffer_id,
                        needed,
                        budget,
                        busiest_buffer: None,
                    };
                }
                Err(_) => {
                    return SessionResult::Error {
                        message: "edit ranges overlap, are out of bounds, or split UTF-8".into(),
                    };
                }
            }
        };
        // For recorded editor edits, the receipt carries the exact movement
        // delta and the recorded after-set. The delta is derived from THIS
        // transition's actual edits (E-13): a batch of disjoint ops yields
        // one span per op — the tree stores the batch as one combined node
        // edit (D-06), which is the right truth for undo/restore walk
        // receipts but not for mapping one apply receipt.
        let (after, primary) =
            recorded_after.map_or((None, None), |(set, primary)| (Some(set), Some(primary)));
        let mut spans: Vec<flavite_buffer::history::MovementSpan> = ops
            .iter()
            .map(|op| flavite_buffer::history::MovementSpan {
                start: op.range.start.0,
                end: op.range.end.0,
                replacement_len: op.replacement.len(),
            })
            .collect();
        let truncated = spans.len() > flavite_buffer::history::MAX_MOVEMENT_SPANS;
        if truncated {
            spans.clear();
        }
        let movement = Some(flavite_buffer::history::HistoryMovement {
            selections: after.clone(),
            step_ends: if spans.is_empty() {
                Vec::new()
            } else {
                vec![spans.len()]
            },
            spans,
            truncated,
            primary,
        });
        let after_selections = after;

        // RFC-0008 D1/S7: freeze the single-edit changed-range hint with the
        // new revision. The model's `last_transition_ops` is only populated
        // by undo/redo transitions, so forward applies derive the hint from
        // the applied ops here (exactly one op → hint; multi-op batches →
        // `None`). Publication is an O(1) root clone (RFC-0011 D-11).
        let hint = last_edit_hint(&ops);
        self.publish_shared_text(buffer, hint);

        SessionResult::Success(CommandResult::EditsApplied {
            buffer_id,
            new_revision,
            movement,
            after_selections,
            unit,
        })
    }

    /// Save a note.
    pub(super) fn save_note(&self, path: PathBuf) -> SessionResult {
        if self.leased_by_replace(&path) {
            return SessionResult::ActionRequired {
                code: "replacement-in-progress",
                data: Some(path.display().to_string()),
            };
        }
        let buffer_id = {
            self.buffer_manager
                .lock_recovering()
                .get_buffer(&path)
                .map(|buffer| buffer.buffer_id())
        };
        let Some(buffer_id) = buffer_id else {
            return SessionResult::Error {
                message: "Buffer not found".to_string(),
            };
        };
        let (
            bytes,
            revision,
            base_hash,
            base_bytes,
            state,
            source_format,
            leading_signature,
            nul_content,
        ) = {
            let mut manager = self.buffer_manager.lock_recovering();
            let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
                return SessionResult::Error {
                    message: "Buffer not found".into(),
                };
            };
            buffer.model_mut().seal_undo_group();
            // Strict descriptor serialization before any stage exists: a
            // strict-ASCII draft holding non-ASCII content fails here with
            // zero filesystem effects, the draft stays intact/recoverable,
            // and autosave pauses with one coalesced actionable error
            // (§6.10, FR-22). Explicit conversion clears the condition.
            let bytes = match buffer.model().try_to_source_bytes() {
                Ok(bytes) => bytes,
                Err(error) => {
                    let unencodable =
                        matches!(error, flavite_encoding::CodecError::Unencodable { .. });
                    let code = if unencodable {
                        crate::encoding::UNENCODABLE_CODE
                    } else {
                        crate::encoding::OUTPUT_LIMIT_CODE
                    };
                    self.notice.send(crate::channels::Notice::ActionRequired {
                        code,
                        note: Some(flavite_buffer::manager::NoteRef::new(path.clone())),
                    });
                    return SessionResult::ActionRequired {
                        code,
                        data: Some(crate::encoding::codec_limit_kind_code(&error).to_owned()),
                    };
                }
            };
            // The FEFF/NUL probes are computed under the lock from bounded
            // slices: no owned copy of a 32 MiB note, no full-document scan
            // (the NUL probe is windowed, RFC-0011 S3).
            let leading_signature = buffer.text().starts_with('\u{FEFF}');
            let nul_content = crate::encoding::contains_nul_in_probe_windows(buffer.text());
            (
                bytes,
                buffer.revision(),
                buffer.base_hash(),
                buffer.base_bytes().to_vec(),
                buffer.state(),
                buffer.model().source_format(),
                leading_signature,
                nul_content,
            )
        };
        if !state.allows_manual_save() {
            return SessionResult::Conflict { path };
        }
        let precondition = if self.absent_on_open.lock_recovering().contains(&path) {
            DiskPrecondition::Absent
        } else if let Some(hash) = base_hash {
            DiskPrecondition::Existing(hash.as_bytes())
        } else {
            return SessionResult::Error {
                message: "buffer has no disk base; explicit create resolution is required".into(),
            };
        };
        let request_id = self.next_request_id();
        let note_key = native_note_key(&path, &self.identity.root);
        // §6.10: persist the format-binding intent BEFORE a source effect
        // whose interpretation depends on hint metadata (BOM-less UTF-16,
        // explicit ASCII, leading signature-shaped content, NUL-bearing
        // content). The intent cannot be persisted -> the save is refused
        // typed: an ambiguous source is never advertised as durably
        // configured, and a green Saved receipt always implies a durably
        // reachable descriptor.
        let needs_hint = source_format.encoding() != flavite_encoding::FileEncoding::Utf8
            || source_format.bom()
            || leading_signature
            || nul_content;
        if needs_hint {
            let hex_key = hex::encode(&note_key);
            let intent = crate::encoding::BindingIntent {
                native_key: hex_key.clone(),
                old_raw_hash: base_hash.map(|hash| hash.as_bytes()).unwrap_or([0u8; 32]),
                output_raw_hash: *blake3::hash(&bytes).as_bytes(),
                encoding: source_format.encoding(),
                bom: source_format.bom(),
                preserve_leading_signature: leading_signature && !source_format.bom(),
                nul_content_confirmed: nul_content,
            };
            if let Err(error) = self.encoding_hints.update(|record| {
                record.intents.insert(hex_key, intent);
            }) {
                tracing::warn!(path = %path.display(), ?error, "format-binding intent refused");
                return SessionResult::ActionRequired {
                    code: crate::encoding::HINT_UNAVAILABLE_CODE,
                    data: None,
                };
            }
        }
        let request = SaveRequest {
            request_id,
            path,
            note_key,
            bytes,
            merge_base: base_bytes,
            precondition,
            buffer_id: buffer_id.as_u64(),
            revision: revision.as_u64(),
        };

        let mut flights = self.save_flights.lock_recovering();
        let outstanding = self.completions.lock_recovering().len()
            + flights
                .values()
                .map(|flight| 1 + usize::from(flight.queued.is_some()))
                .sum::<usize>();
        if outstanding + self.reconcile_flights.lock_recovering().len()
            >= MAX_PENDING_SAVE_OPERATIONS
        {
            return SessionResult::Busy;
        }
        if let Some(flight) = flights.get_mut(&buffer_id.as_u64()) {
            if let Some(superseded) = flight.queued.replace(request) {
                self.record_completion(
                    superseded.request_id,
                    SessionResult::Superseded {
                        request_id: superseded.request_id,
                        by_request: request_id,
                    },
                );
            }
            return SessionResult::Pending { request_id };
        }
        match self.actor.submit_save(request.clone()) {
            Ok(response) => {
                flights.insert(
                    buffer_id.as_u64(),
                    SaveFlight {
                        request,
                        response,
                        queued: None,
                    },
                );
                SessionResult::Pending { request_id }
            }
            Err(error) => SessionResult::Error {
                message: error.to_string(),
            },
        }
    }

    /// Trigger a reconcile.
    pub(super) fn reconcile(&self, scope: ReconcileScope, mode: ReconcileMode) -> SessionResult {
        let request_id = self.next_request_id();
        let flights = self.save_flights.lock_recovering();
        let outstanding = self.completions.lock_recovering().len()
            + flights
                .values()
                .map(|flight| 1 + usize::from(flight.queued.is_some()))
                .sum::<usize>()
            + self.reconcile_flights.lock_recovering().len();
        drop(flights);
        if outstanding >= MAX_PENDING_SAVE_OPERATIONS {
            return SessionResult::Busy;
        }
        match self.actor.submit_reconcile(scope, mode) {
            Ok(response) => {
                self.reconcile_flights
                    .lock_recovering()
                    .insert(request_id, response);
                SessionResult::Pending { request_id }
            }
            Err(crate::actor::VaultActorError::Busy) => SessionResult::Busy,
            Err(error) => SessionResult::Error {
                message: error.to_string(),
            },
        }
    }

    pub(super) fn rename_note(
        &self,
        from: PathBuf,
        to: PathBuf,
        strategy: RenameStrategy,
    ) -> SessionResult {
        if self.leased_by_replace(&from) || self.leased_by_replace(&to) {
            return SessionResult::ActionRequired {
                code: "replacement-in-progress",
                data: Some(from.display().to_string()),
            };
        }
        let from = if from.is_absolute() {
            from
        } else {
            self.identity.root.join(from)
        };
        let to = if to.is_absolute() {
            to
        } else {
            self.identity.root.join(to)
        };
        if self.buffer_manager.lock_recovering().has_buffer(&to) {
            return SessionResult::Error {
                message: format!("destination-open: {}", to.display()),
            };
        }
        let (buffer_ids, buffer_revisions) = {
            let manager = self.buffer_manager.lock_recovering();
            let mut buffer_ids = HashMap::new();
            let mut buffer_revisions = HashMap::new();
            for (path, buffer_id) in manager.open_paths() {
                if let Ok(relative) = path.strip_prefix(&self.identity.root) {
                    buffer_ids.insert(relative.to_path_buf(), buffer_id.as_u64());
                    if let Some(buffer) = manager.get_buffer_by_id(buffer_id) {
                        buffer_revisions.insert(buffer_id.as_u64(), buffer.revision().as_u64());
                    }
                }
            }
            (buffer_ids, buffer_revisions)
        };
        let outstanding = self.completions.lock_recovering().len()
            + self.save_flights.lock_recovering().len()
            + self.reconcile_flights.lock_recovering().len()
            + self.rename_flights.lock_recovering().len();
        if outstanding >= MAX_PENDING_SAVE_OPERATIONS {
            return SessionResult::Busy;
        }
        let request_id = self.next_request_id();
        match self.actor.submit_rename(
            from.clone(),
            to.clone(),
            strategy,
            buffer_ids,
            buffer_revisions,
        ) {
            Ok(response) => {
                self.rename_flights
                    .lock_recovering()
                    .insert(request_id, (from, to, response));
                SessionResult::Pending { request_id }
            }
            Err(crate::actor::VaultActorError::Busy) => SessionResult::Busy,
            Err(error) => SessionResult::Error {
                message: error.to_string(),
            },
        }
    }
}
