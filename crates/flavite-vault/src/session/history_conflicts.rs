use super::*;

impl Session {
    /// Undo an edit.
    /// Close the current typing group under the same revision guard as edits.
    /// This never creates an undo node or changes document freshness.
    /// Issue one editor operation ticket for `buffer_id` (FEUX-0002 E-5).
    /// Returns `None` when the per-buffer pending cap is reached.
    pub fn issue_editor_operation(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        view: Option<crate::editor_receipts::EditorViewStamp>,
    ) -> Option<crate::editor_receipts::OperationId> {
        let _turn = self.driving_turn.lock_recovering();
        if self
            .buffer_manager
            .lock_recovering()
            .get_buffer_by_id(buffer_id)?
            .revision()
            != revision
        {
            return None;
        }
        if let Some(stamp) = view
            && self.editor_views.lock_recovering().get(&stamp.view)
                != Some(&(buffer_id, revision, stamp))
        {
            return None;
        }
        self.editor_operations
            .lock_recovering()
            .issue(buffer_id.as_u64(), revision.as_u64(), view)
    }

    /// Mirror canonical committed view output for admission, never UI behavior.
    pub fn commit_editor_view(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        stamp: crate::editor_receipts::EditorViewStamp,
    ) {
        let _turn = self.driving_turn.lock_recovering();
        self.editor_views
            .lock_recovering()
            .insert(stamp.view, (buffer_id, revision, stamp));
    }

    pub fn release_editor_view(&self, view: u128) {
        let _turn = self.driving_turn.lock_recovering();
        self.editor_views.lock_recovering().remove(&view);
        self.editor_operations.lock_recovering().cancel_view(view);
    }

    pub fn cancel_editor_view_operations(&self, view: u128) {
        let _turn = self.driving_turn.lock_recovering();
        self.editor_operations.lock_recovering().cancel_view(view);
    }

    /// Cancel a pending editor operation (host-initiated). Returns whether a
    /// pending operation was consumed; a terminal operation reports `false`.
    pub fn cancel_editor_operation(&self, op: &crate::editor_receipts::OperationId) -> bool {
        // Installation and cancellation linearize on the same Session turn.
        let _turn = self.driving_turn.lock_recovering();
        self.editor_operations.lock_recovering().cancel(op)
    }

    /// Admit one editor operation (dedup/expiry check).
    #[must_use]
    pub fn admit_editor_operation(
        &self,
        op: &crate::editor_receipts::OperationId,
    ) -> crate::editor_receipts::TicketStatus {
        self.editor_operations.lock_recovering().admit(op)
    }

    /// Complete an editor operation with a terminal outcome.
    pub fn complete_editor_operation(
        &self,
        op: &crate::editor_receipts::OperationId,
        outcome: crate::editor_receipts::Outcome,
    ) {
        self.editor_operations
            .lock_recovering()
            .complete(op, outcome);
    }

    pub fn seal_undo_group(&self, buffer_id: BufferId, revision: Revision) -> SessionResult {
        let _turn = self.driving_turn.lock_recovering();
        self.pump_external_changes_inner();
        let mut manager = self.buffer_manager.lock_recovering();
        let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
            return SessionResult::Error {
                message: "Buffer is no longer open".into(),
            };
        };
        if buffer.revision() != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            };
        }
        buffer.model_mut().seal_undo_group();
        SessionResult::Success(CommandResult::UndoGroupSealed {
            buffer_id,
            revision,
        })
    }

    pub(super) fn editing_history(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        cursor: Option<flavite_buffer::history::HistoryCursor>,
        limit: usize,
    ) -> SessionResult {
        let manager = self.buffer_manager.lock_recovering();
        let Some(buffer) = manager.get_buffer_by_id(buffer_id) else {
            return SessionResult::Error {
                message: "Buffer is no longer open".into(),
            };
        };
        if buffer.revision() != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            };
        }
        match buffer.model().history_page(cursor, limit) {
            Ok(page) => SessionResult::Success(CommandResult::EditingHistory {
                buffer_id,
                revision,
                page,
            }),
            Err(error) => SessionResult::Error {
                message: error.to_string(),
            },
        }
    }

    pub(super) fn restore_editing_state(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        target: flavite_buffer::history::HistoryTarget,
    ) -> SessionResult {
        let mut manager = self.lock_buffer_manager();
        if manager
            .path_for_id(buffer_id)
            .is_some_and(|path| self.leased_by_replace(path))
        {
            return self.replacement_in_progress();
        }
        let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
            return SessionResult::Error {
                message: "Buffer is no longer open".into(),
            };
        };
        if buffer.revision() != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            };
        }
        match buffer.restore_editing_state(target) {
            Ok(revision) => {
                // RFC-0011 D-11: restore is a transition; publish the root.
                self.publish_shared_text_from_model(buffer);
                SessionResult::Success(CommandResult::EditingStateRestored {
                    buffer_id,
                    revision,
                    movement: buffer
                        .model()
                        .history_movement()
                        .expect("successful restore has a receipt")
                        .clone(),
                })
            }
            Err(error) => SessionResult::Error {
                message: error.to_string(),
            },
        }
    }

    pub(super) fn undo(&self, buffer_id: BufferId, revision: Revision) -> SessionResult {
        let mut buffer_manager = self.lock_buffer_manager();
        if buffer_manager
            .path_for_id(buffer_id)
            .is_some_and(|path| self.leased_by_replace(path))
        {
            return self.replacement_in_progress();
        }

        // Get the buffer and call undo on its model
        if let Some(buffer) = buffer_manager.get_buffer_by_id_mut(buffer_id) {
            if buffer.revision() != revision {
                return SessionResult::StaleRevision {
                    buffer_id,
                    expected: revision,
                    actual: buffer.revision(),
                };
            }
            if let Some(new_revision) = buffer.undo() {
                let tags = buffer
                    .model()
                    .last_transition_ops()
                    .iter()
                    .filter_map(|op| op.journal.clone())
                    .collect::<Vec<_>>();
                for tag in tags {
                    if let Err(message) = self
                        .actor
                        .cancel_journal_item(tag.txn_id.clone(), tag.item_id)
                    {
                        return SessionResult::Error { message };
                    }
                    self.memo_cancel(buffer_id, (tag.txn_id, tag.item_id));
                }
                // RFC-0011 D-11: every transition publishes an O(1) root.
                self.publish_shared_text_from_model(buffer);
                SessionResult::Success(CommandResult::UndoPerformed {
                    buffer_id,
                    new_revision,
                    movement: buffer.model().history_movement().cloned(),
                })
            } else {
                SessionResult::Error {
                    message: "Nothing to undo".to_string(),
                }
            }
        } else {
            SessionResult::Error {
                message: "Buffer not found".to_string(),
            }
        }
    }

    /// Redo an edit.
    pub(super) fn redo(&self, buffer_id: BufferId, revision: Revision) -> SessionResult {
        let mut buffer_manager = self.lock_buffer_manager();
        if buffer_manager
            .path_for_id(buffer_id)
            .is_some_and(|path| self.leased_by_replace(path))
        {
            return self.replacement_in_progress();
        }

        // Get the buffer and call redo on its model
        if let Some(buffer) = buffer_manager.get_buffer_by_id_mut(buffer_id) {
            if buffer.revision() != revision {
                return SessionResult::StaleRevision {
                    buffer_id,
                    expected: revision,
                    actual: buffer.revision(),
                };
            }
            let cancelled_tags: Vec<(String, u64)> = buffer
                .model()
                .next_redo_ops()
                .iter()
                .filter_map(|op| op.journal.as_ref())
                .map(|tag| (tag.txn_id.clone(), tag.item_id))
                .collect();
            if self
                .journal_memos
                .lock_recovering()
                .get(&buffer_id)
                .is_some_and(|memo| {
                    cancelled_tags
                        .iter()
                        .any(|key| memo.cancelled.contains(key))
                })
            {
                return SessionResult::Error {
                    message: "redo-after-cancel".into(),
                };
            }
            if let Some(new_revision) = buffer.redo() {
                // RFC-0011 D-11: every transition publishes an O(1) root.
                self.publish_shared_text_from_model(buffer);
                SessionResult::Success(CommandResult::RedoPerformed {
                    buffer_id,
                    new_revision,
                    movement: buffer.model().history_movement().cloned(),
                })
            } else {
                SessionResult::Error {
                    message: "Nothing to redo".to_string(),
                }
            }
        } else {
            SessionResult::Error {
                message: "Buffer not found".to_string(),
            }
        }
    }

    /// Resolve a conflict.
    pub(super) fn resolve_conflict(
        &self,
        path: PathBuf,
        resolution: ConflictResolution,
    ) -> SessionResult {
        match resolution {
            ConflictResolution::KeepMine => self.resolve_keep_mine(path),
            ConflictResolution::Reload => self.resolve_reload(path),
            ConflictResolution::SaveAs { new_path } => {
                // Save as new file
                SessionResult::ActionRequired {
                    code: "save-as-confirm",
                    data: Some(new_path.display().to_string()),
                }
            }
            ConflictResolution::Merge => self.prepare_merge(path),
        }
    }

    pub(super) fn resolve_keep_mine(&self, path: PathBuf) -> SessionResult {
        let Some(buffer_id) = self.get_buffer_id(&path) else {
            return SessionResult::Error {
                message: "Buffer not found".into(),
            };
        };
        let Some(theirs) = self.actor.read_file(path.clone()).ok().flatten() else {
            return SessionResult::ActionRequired {
                code: "file-deleted",
                data: Some(path.display().to_string()),
            };
        };
        if let Err(error) = self.actor.snapshot_history(
            native_note_key(&path, &self.identity.root),
            theirs.clone(),
            crate::history::HistoryReason::ConflictResolution,
        ) {
            return SessionResult::Error {
                message: format!("could not snapshot conflict bytes: {error}"),
            };
        }
        let mut manager = self.buffer_manager.lock_recovering();
        match manager.get_buffer_by_id_mut(buffer_id).and_then(|buffer| {
            buffer
                .resolve_keep_local(&theirs, DecodePolicy::Auto)
                .map(|_| ())
        }) {
            Some(()) => {
                // RFC-0011 D-11: conflict resolution is a transition.
                if let Some(buffer) = manager.get_buffer_by_id(buffer_id) {
                    self.publish_shared_text(buffer, None);
                }
                SessionResult::Success(CommandResult::ConflictResolved)
            }
            None => self.encoding_choice_required(
                &path,
                &ChoiceReason::InvalidInput {
                    kind: crate::encoding::InvalidKind::Other,
                    observed_raw_hash: *blake3::hash(&theirs).as_bytes(),
                },
            ),
        }
    }

    pub(super) fn resolve_reload(&self, path: PathBuf) -> SessionResult {
        let Some(buffer_id) = self.get_buffer_id(&path) else {
            return SessionResult::Error {
                message: "Buffer not found".into(),
            };
        };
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
        let mut manager = self.buffer_manager.lock_recovering();
        match manager
            .get_buffer_by_id_mut(buffer_id)
            .and_then(|buffer| buffer.reload_from_disk(&theirs, DecodePolicy::Auto))
        {
            Some(_) => {
                // RFC-0011 D-11: reload is a transition.
                if let Some(buffer) = manager.get_buffer_by_id(buffer_id) {
                    self.publish_shared_text(buffer, None);
                }
                SessionResult::Success(CommandResult::ConflictResolved)
            }
            None => self.encoding_choice_required(
                &path,
                &ChoiceReason::InvalidInput {
                    kind: crate::encoding::InvalidKind::Other,
                    observed_raw_hash: *blake3::hash(&theirs).as_bytes(),
                },
            ),
        }
    }

    pub(super) fn prepare_merge(&self, path: PathBuf) -> SessionResult {
        let Some(buffer_id) = self.get_buffer_id(&path) else {
            return SessionResult::Error {
                message: "Buffer not found".into(),
            };
        };
        let Some(theirs) = self.actor.read_file(path.clone()).ok().flatten() else {
            return SessionResult::ActionRequired {
                code: "file-deleted",
                data: Some(path.display().to_string()),
            };
        };
        let (base, mine, revision, base_format) = {
            let manager = self.buffer_manager.lock_recovering();
            match manager.get_buffer_by_id(buffer_id) {
                Some(buffer) => (
                    buffer.base_bytes().to_vec(),
                    buffer.model().decoded_text().into_bytes(),
                    buffer.revision(),
                    buffer.base_format(),
                ),
                None => {
                    return SessionResult::Error {
                        message: "Buffer not found".into(),
                    };
                }
            }
        };
        if let Err(error) = self.actor.snapshot_history(
            native_note_key(&path, &self.identity.root),
            theirs.clone(),
            crate::history::HistoryReason::Merge,
        ) {
            return SessionResult::Error {
                message: format!("could not snapshot merge input: {error}"),
            };
        }
        // §6.10: decode base/mine/theirs independently under their own
        // captured descriptors, then merge the decoded layers (physical EOLs
        // preserved, no BOM). A decode failure is a typed choice request,
        // never a partial merge or a lossy reinterpretation.
        let limits = flavite_encoding::DecodeLimits::default();
        // Owned inputs move into the decode map without a source copy, and
        // the decoded layer moves out without a text copy. The remote
        // layer's raw hash is taken before the move.
        let theirs_disk_hash = *blake3::hash(&theirs).as_bytes();
        let decode_layer = |bytes: Vec<u8>,
                            policy: flavite_encoding::DecodePolicy|
         -> Result<String, flavite_encoding::CodecError> {
            flavite_encoding::decode_vec(bytes, policy, &limits, &flavite_encoding::NOT_CANCELLED)
                .map(flavite_encoding::DecodedContent::into_text)
        };
        let base_policy = base_format
            .map(flavite_encoding::DecodePolicy::Explicit)
            .unwrap_or(flavite_encoding::DecodePolicy::Auto);
        let (Ok(base), Ok(mine), Ok(theirs_text)) = (
            decode_layer(base, base_policy),
            String::from_utf8(mine)
                .map_err(|_| flavite_encoding::CodecError::InvalidUtf8 { source_byte: 0 }),
            decode_layer(theirs, flavite_encoding::DecodePolicy::Auto),
        ) else {
            return SessionResult::ActionRequired {
                code: "merge-unsupported-encoding",
                data: Some(path.display().to_string()),
            };
        };
        SessionResult::MergeReady {
            path,
            buffer_id,
            revision,
            disk_hash: theirs_disk_hash,
            result: crate::merge::three_way_merge(&base, &mine, &theirs_text),
        }
    }

    pub(super) fn apply_merge(
        &self,
        path: PathBuf,
        buffer_id: BufferId,
        revision: Revision,
        expected_disk_hash: [u8; 32],
        merged_bytes: Vec<u8>,
    ) -> SessionResult {
        if self.leased_by_replace(&path) {
            return self.replacement_in_progress();
        }
        let Some(theirs) = self.actor.read_file(path.clone()).ok().flatten() else {
            return SessionResult::ActionRequired {
                code: "file-deleted",
                data: Some(path.display().to_string()),
            };
        };
        if blake3::hash(&theirs).as_bytes() != &expected_disk_hash {
            if let Some(buffer) = self
                .buffer_manager
                .lock_recovering()
                .get_buffer_by_id_mut(buffer_id)
            {
                buffer.mark_conflicted_disk_hash(*blake3::hash(&theirs).as_bytes());
            }
            return SessionResult::Conflict { path };
        }
        if let Err(error) = self.actor.snapshot_history(
            native_note_key(&path, &self.identity.root),
            theirs.clone(),
            crate::history::HistoryReason::Merge,
        ) {
            return SessionResult::Error {
                message: format!("could not snapshot merge disk input: {error}"),
            };
        }
        let mine = {
            let manager = self.buffer_manager.lock_recovering();
            let Some(buffer) = manager.get_buffer_by_id(buffer_id) else {
                return SessionResult::Error {
                    message: "merge preview buffer was closed".into(),
                };
            };
            if buffer.revision() != revision {
                return SessionResult::StaleRevision {
                    buffer_id,
                    expected: revision,
                    actual: buffer.revision(),
                };
            }
            history_bytes(buffer)
        };
        if let Err(error) = self.actor.snapshot_history(
            native_note_key(&path, &self.identity.root),
            mine,
            crate::history::HistoryReason::ConflictResolution,
        ) {
            return SessionResult::Error {
                message: format!("could not snapshot merge buffer: {error}"),
            };
        }
        let mut manager = self.buffer_manager.lock_recovering();
        let Some(buffer) = manager.get_buffer_by_id_mut(buffer_id) else {
            return SessionResult::Error {
                message: "merge preview buffer was closed".into(),
            };
        };
        if buffer.revision() != revision {
            return SessionResult::StaleRevision {
                buffer_id,
                expected: revision,
                actual: buffer.revision(),
            };
        }
        match buffer.apply_resolved_merge(&merged_bytes, &theirs, DecodePolicy::Auto) {
            Some(new_revision) => {
                // RFC-0011 D-11: merge is a transition (external source).
                self.publish_shared_text(buffer, None);
                SessionResult::Success(CommandResult::EditsApplied {
                    buffer_id,
                    new_revision,
                    movement: None,
                    after_selections: None,
                    unit: None,
                })
            }
            None => SessionResult::Error {
                message: "merge output is invalid UTF-8 or exceeds the note size limit".into(),
            },
        }
    }

    /// Reopen one note under an explicit source-format interpretation
    /// (§6.10). Guards: exact current raw hash, no pending save, and — for
    /// an open buffer — no unsaved text. A clean reopen reinterprets the
    /// shared buffer (all views observe the new revision/descriptor), starts
    /// a fresh Undo root, and binds the confirmed hint to the observed hash.
    pub(super) fn reopen_encoding(
        &self,
        path: PathBuf,
        expected_raw_hash: [u8; 32],
        encoding: flavite_encoding::FileEncoding,
        bom: crate::encoding::BomMode,
    ) -> SessionResult {
        let Some(bytes) = self.actor.read_file(path.clone()).ok().flatten() else {
            return SessionResult::ActionRequired {
                code: "file-deleted",
                data: Some(path.display().to_string()),
            };
        };
        let observed = *blake3::hash(&bytes).as_bytes();
        if observed != expected_raw_hash {
            // A stale precondition is a re-read, never a decode under bytes
            // the caller never saw.
            return SessionResult::ActionRequired {
                code: crate::encoding::STALE_SOURCE_CODE,
                data: None,
            };
        }
        // Resolve the concrete descriptor from the family + BOM intent
        // against the actual bytes (§6.10): `Auto` strips a matching
        // signature for the requested family, `Present` requires it,
        // `Absent` preserves signature-shaped leading bytes as content.
        let signature: &[u8] = encoding.signature();
        let format = match bom {
            crate::encoding::BomMode::Auto
                if !signature.is_empty() && bytes.starts_with(signature) =>
            {
                flavite_encoding::SourceFormat::new(encoding, true)
            }
            crate::encoding::BomMode::Present => {
                flavite_encoding::SourceFormat::new(encoding, true)
            }
            _ => flavite_encoding::SourceFormat::new(encoding, false),
        };
        let format = match format {
            Ok(format) => format,
            // ASCII+BOM is an invalid descriptor combination (§6.10).
            Err(_) => {
                return SessionResult::Error {
                    message: "ascii cannot be combined with a BOM".into(),
                };
            }
        };
        // Decode once under the explicit descriptor before touching state.
        let snapshot = match flavite_syntax::text::TextSnapshot::with_policy(
            &bytes,
            DecodePolicy::Explicit(format),
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let reason = match &error {
                    flavite_syntax::text::TextError::Codec(
                        flavite_encoding::CodecError::BomConflict,
                    ) => ChoiceReason::BomConflict {
                        observed_raw_hash: observed,
                    },
                    flavite_syntax::text::TextError::Codec(
                        flavite_encoding::CodecError::UnsupportedOrAmbiguousBom,
                    ) => ChoiceReason::UnsupportedOrAmbiguousBom {
                        observed_raw_hash: observed,
                    },
                    flavite_syntax::text::TextError::Codec(codec) => ChoiceReason::InvalidInput {
                        kind: crate::encoding::InvalidKind::from_codec(codec),
                        observed_raw_hash: observed,
                    },
                };
                return self.encoding_choice_required(&path, &reason);
            }
        };
        let (buffer_id, revision) = {
            let mut manager = self.buffer_manager.lock_recovering();
            match manager.get_buffer(&path).map(|buffer| buffer.buffer_id()) {
                Some(buffer_id) => {
                    if self
                        .save_flights
                        .lock_recovering()
                        .contains_key(&buffer_id.as_u64())
                    {
                        return SessionResult::ActionRequired {
                            code: crate::encoding::SAVE_PENDING_CODE,
                            data: None,
                        };
                    }
                    let is_dirty = manager
                        .get_buffer(&path)
                        .is_some_and(flavite_buffer::state::Buffer::is_dirty);
                    if is_dirty {
                        // DirtyBufferActionRequired: save with the current
                        // format, convert-then-save, or cancel — never an
                        // implicit discard of unsaved text (§6.10).
                        return SessionResult::ActionRequired {
                            code: crate::encoding::DIRTY_BUFFER_CODE,
                            data: None,
                        };
                    }
                    manager
                        .get_buffer_mut(&path)
                        .expect("buffer presence just checked")
                        .reopen_with_snapshot(snapshot, &bytes);
                    let buffer = manager.get_buffer(&path).expect("buffer present");
                    (buffer.buffer_id(), buffer.revision())
                }
                None => {
                    let (buffer, _transition) = manager.open_note_snapshot(path.clone(), snapshot);
                    (buffer.buffer_id(), buffer.revision())
                }
            }
        };
        self.note_buffer_transition();
        // RFC-0011 D-11: reopen reinterprets the shared buffer — publish the
        // new root (hint `None`; external source).
        if let Some(buffer) = self
            .buffer_manager
            .lock_recovering()
            .get_buffer_by_id(buffer_id)
        {
            self.publish_shared_text(buffer, None);
        }
        self.bind_save_hint(&path, format, observed, &bytes);
        let _ = self.pulse.send(crate::channels::Pulse::Invalidate {
            note: flavite_buffer::manager::NoteRef::new(path),
        });
        SessionResult::Success(CommandResult::EncodingReopened {
            buffer_id,
            revision,
        })
    }

    /// Convert an open buffer's save format (§6.10): validates whole-note
    /// representability/output limits before installing any metadata, keeps
    /// the decoded text and Undo lineage, and records one isolated boundary.
    pub(super) fn convert_encoding(
        &self,
        buffer_id: BufferId,
        revision: Revision,
        target: flavite_encoding::SourceFormat,
    ) -> SessionResult {
        let mut manager = self.buffer_manager.lock_recovering();
        if manager
            .path_for_id(buffer_id)
            .is_some_and(|path| self.leased_by_replace(path))
        {
            return self.replacement_in_progress();
        }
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
        match buffer.model_mut().try_convert_source_format(target) {
            Ok(new_revision) => {
                // RFC-0011 D-11: format conversion is a transition (same
                // bytes, new descriptor/version).
                self.publish_shared_text(buffer, None);
                SessionResult::Success(CommandResult::EncodingConverted {
                    buffer_id,
                    new_revision,
                })
            }
            Err(error) => {
                let code = if matches!(error, flavite_encoding::CodecError::Unencodable { .. }) {
                    crate::encoding::UNENCODABLE_CODE
                } else {
                    crate::encoding::OUTPUT_LIMIT_CODE
                };
                SessionResult::ActionRequired {
                    code,
                    data: Some(crate::encoding::codec_limit_kind_code(&error).to_owned()),
                }
            }
        }
    }

    /// Bind the confirmed save-format hint for one source when its
    /// interpretation depends on more than plain BOM-less UTF-8 (§6.10).
    /// Write failure is logged — the next open re-asks instead of silently
    /// advertising a durably configured choice.
    pub(super) fn bind_save_hint(
        &self,
        path: &Path,
        format: flavite_encoding::SourceFormat,
        observed_raw_hash: [u8; 32],
        bytes: &[u8],
    ) {
        let leading_signature = bytes.starts_with("\u{FEFF}".as_bytes());
        let nul_content = bytes.contains(&0);
        let needs_hint = format.encoding() != flavite_encoding::FileEncoding::Utf8
            || format.bom()
            || leading_signature
            || nul_content;
        if !needs_hint {
            return;
        }
        match self.confirm_encoding_hint(
            path,
            format,
            observed_raw_hash,
            leading_signature,
            nul_content,
        ) {
            Ok(_) => {
                // The binding is durable: retire any pre-save intent for
                // this source (§6.10 "retire the intent only after that
                // metadata is durable").
                let native_key = hex::encode(native_note_key(path, &self.identity.root));
                let _ = self.encoding_hints.update(|record| {
                    record.intents.remove(&native_key);
                });
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), ?error, "encoding hint binding failed");
            }
        }
    }

    pub(super) fn restore_recovery(&self, path: PathBuf) -> SessionResult {
        let Some(writer) = &self.recovery_writer else {
            return SessionResult::Error {
                message: "recovery storage is unavailable".into(),
            };
        };
        let key = native_note_key(&path, &self.identity.root);
        let Some(recovery) = writer.lock_recovering().read_for_note_key(&key) else {
            return SessionResult::Error {
                message: "no valid recovery snapshot exists for this note".into(),
            };
        };
        let disk = match self.actor.read_file(path.clone()) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => Vec::new(),
            Err(error) => {
                return SessionResult::Error {
                    message: error.to_string(),
                };
            }
        };
        if !self.is_open(&path) {
            match self.open_note(path.clone(), OpenPolicy::CreateIfMissing) {
                SessionResult::Success(_) => {}
                SessionResult::Pending { request_id } => {
                    match self.wait_for_operation_holding_turn(request_id) {
                        SessionResult::Success(_) => {}
                        other => return other,
                    }
                }
                other => return other,
            }
        }
        let Some(buffer_id) = self.get_buffer_id(&path) else {
            return SessionResult::Error {
                message: "buffer disappeared while restoring recovery".into(),
            };
        };
        let recovered = match recovery.to_source_bytes() {
            Ok(bytes) => bytes,
            // The recorded draft is not representable under its own
            // descriptor; refusing is honest, the draft stays recoverable.
            Err(error) => {
                return self.encoding_choice_required(
                    &path,
                    &ChoiceReason::InvalidInput {
                        kind: crate::encoding::InvalidKind::from_codec(&error),
                        observed_raw_hash: [0u8; 32],
                    },
                );
            }
        };
        let transition = self
            .buffer_manager
            .lock_recovering()
            .get_buffer_by_id_mut(buffer_id)
            .and_then(|buffer| {
                buffer.restore_recovery(
                    &recovered,
                    DecodePolicy::Explicit(recovery.source_format),
                    &disk,
                    recovery.base_hash,
                    DecodePolicy::Auto,
                )
            });
        if transition.is_none() {
            return SessionResult::Error {
                message: "recovery snapshot could not be applied".into(),
            };
        }
        // RFC-0011 D-11: recovery restore is a transition (external source).
        if let Some(buffer) = self
            .buffer_manager
            .lock_recovering()
            .get_buffer_by_id(buffer_id)
        {
            self.publish_shared_text(buffer, None);
        }
        if recovery.base_hash.is_some_and(|base| {
            base != flavite_buffer::revision::BaseHash::from_bytes(*blake3::hash(&disk).as_bytes())
        }) {
            self.notice.send(crate::channels::Notice::Conflict {
                note: flavite_buffer::manager::NoteRef::new(path.clone()),
            });
        }
        let revision = self
            .buffer_manager
            .lock_recovering()
            .get_buffer_by_id(buffer_id)
            .map(|buffer| buffer.revision())
            .unwrap_or(Revision::INITIAL);
        SessionResult::Success(CommandResult::RecoveryRestored {
            buffer_id,
            revision,
        })
    }

    pub(super) fn discard_recovery(&self, path: PathBuf) -> SessionResult {
        let Some(writer) = &self.recovery_writer else {
            return SessionResult::Error {
                message: "recovery storage is unavailable".into(),
            };
        };
        let key = native_note_key(&path, &self.identity.root);
        if writer.lock_recovering().delete_for_note_key(&key) {
            SessionResult::Success(CommandResult::ConflictResolved)
        } else {
            SessionResult::Error {
                message: "recovery snapshot could not be removed".into(),
            }
        }
    }

    /// Replace an open buffer's content with a local-history snapshot (W10).
    ///
    /// The replacement is one guarded, undoable buffer edit: revision is
    /// checked, disk is never touched here, and the user can undo. The note
    /// must already be open; this command never opens notes implicitly, so
    /// it cannot replay the recovery path's not-open branch.
    pub(super) fn restore_history(
        &self,
        path: PathBuf,
        buffer_id: BufferId,
        revision: Revision,
        hash: String,
    ) -> SessionResult {
        if self.leased_by_replace(&path) {
            return self.replacement_in_progress();
        }
        // The buffer for `path` must be the exact buffer the caller saw:
        // restoring into a buffer belonging to another note is refused.
        {
            let manager = self.buffer_manager.lock_recovering();
            let path_buffer = manager.get_buffer(&path).map(|buffer| buffer.buffer_id());
            if path_buffer != Some(buffer_id) {
                return SessionResult::Error {
                    message: "buffer not found; open the note before restoring history".into(),
                };
            }
        }
        let snapshot = match self
            .actor
            .read_history_snapshot(hash, crate::history::MAX_HISTORY_READ_BYTES)
        {
            Ok(bytes) => bytes,
            Err(message) => return SessionResult::Error { message },
        };
        // §6.10: history blobs are raw serialized source bytes with their
        // recorded provenance. Decode strictly under Auto — UTF-8 and BOM'd
        // UTF-16 decode; anything ambiguous is a typed choice request, never
        // a lossy reinterpretation. The BOM is descriptor-owned and is not
        // re-inserted as content; restored lines inherit the buffer's EOL
        // policy through the normal edit path.
        let text = match flavite_syntax::text::TextSnapshot::new(&snapshot) {
            Ok(decoded) => decoded.text().to_owned(),
            Err(error) => {
                return self.encoding_choice_required(
                    &path,
                    &ChoiceReason::InvalidInput {
                        kind: match error {
                            flavite_syntax::text::TextError::Codec(codec) => {
                                crate::encoding::InvalidKind::from_codec(&codec)
                            }
                        },
                        observed_raw_hash: *blake3::hash(&snapshot).as_bytes(),
                    },
                );
            }
        };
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
                code: "history.state",
                data: None,
            };
        }
        // One undo unit: the full-content replacement never merges with
        // surrounding typing. The range is normalized-text (TextByte)
        // coordinates; the replacement is normalized UTF-8.
        buffer.model_mut().seal_undo_group();
        let end = buffer.model().len();
        let inserted = text.len();
        let mut op = EditOp::new(
            flavite_syntax::text::Span::new(
                flavite_syntax::text::TextByte(0),
                flavite_syntax::text::TextByte(end),
            ),
            text,
        );
        op.boundary = true;
        let result = buffer.apply_local_edits(&[op]);
        buffer.model_mut().seal_undo_group();
        match result {
            Some((new_revision, _)) => {
                // RFC-0011 D-11: history restore is a transition (one
                // boundary op → hint `None`).
                self.publish_shared_text(buffer, None);
                SessionResult::Success(CommandResult::HistoryRestored {
                    buffer_id,
                    new_revision,
                    movement: flavite_buffer::history::HistoryMovement {
                        spans: vec![flavite_buffer::history::MovementSpan {
                            start: 0,
                            end,
                            replacement_len: inserted,
                        }],
                        step_ends: vec![1],
                        truncated: false,
                        selections: None,
                        primary: None,
                    },
                })
            }
            None => SessionResult::Error {
                message: "history snapshot could not be applied".into(),
            },
        }
    }
}
