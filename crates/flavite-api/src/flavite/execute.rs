use super::*;

impl Flavite {
    /// Execute a typed command through the registry.
    pub fn execute(&self, invocation: Invocation) -> ExecutionResult {
        #[cfg(debug_assertions)]
        let turn_started = std::time::Instant::now();
        // `&'static str`: the id outlives the moved invocation.
        #[cfg(debug_assertions)]
        let command_id = invocation.command_id;
        let activation = invocation
            .args
            .get("buffer_id")
            .and_then(serde_json::Value::as_u64)
            .zip(invocation.args.get("operation"))
            .and_then(|(buffer, raw)| {
                crate::editor_commands::OperationArg::deserialize(raw)
                    .ok()?
                    .decode(buffer)
                    .ok()
            });
        let result = self.execute_turn(invocation);
        // A rejected activation is consumed too; repeated denial/schema
        // failures must not leak all 32 pending slots.
        if !result.is_success()
            && !matches!(result, ExecutionResult::Pending { .. })
            && let Some(operation) = activation
        {
            self.session.cancel_editor_operation(&operation);
        }
        // NFR-10: debug builds measure every host turn; release pays nothing.
        #[cfg(debug_assertions)]
        turn_budget::observe(command_id, turn_started);
        result
    }

    /// The turn body: ingress-serialized validation + dispatch + conversion.
    pub(super) fn execute_turn(&self, invocation: Invocation) -> ExecutionResult {
        // RFC-0008 S1 (FR-10): the api turn phase of the keystroke path. The
        // command id is a borrowed &str — no string formatting on the hot
        // path; args are never logged.
        let _api_turn =
            tracing::info_span!("edit.api_turn", command = %invocation.command_id).entered();
        let _turn = self.ingress.lock_recovering();
        if let Err(error) = self
            .command_registry
            .validate(invocation.command_id, &invocation.args)
        {
            let (reason, message) = match error {
                crate::command::CommandValidationError::Unavailable(id) => (
                    RejectionReason::Unavailable,
                    format!("command unavailable: {id}"),
                ),
                crate::command::CommandValidationError::InvalidArgs(message) => {
                    (RejectionReason::InvalidArgs, message)
                }
                crate::command::CommandValidationError::PayloadTooLarge { observed, limit } => (
                    RejectionReason::InvalidArgs,
                    format!(
                        "command payload of {observed} bytes exceeds the {} KiB ({limit}-byte) ceiling",
                        limit / 1024
                    ),
                ),
            };
            return ExecutionResult::Rejected(
                RejectedResult::with_request(reason, invocation.request_id).with_message(message),
            );
        }
        // Every required capability of the spec must be covered; the
        // registry is the single enforcement point (no command-id special
        // cases on the dispatch path).
        // RFC-0008 S7 (debt): the spec is fetched once per turn — three
        // clones per keystroke were being made for read-only checks.
        let spec = self.command_registry.get_spec(invocation.command_id);
        let target = self.command_target(&invocation);
        if let Some(spec) = &spec {
            for required in &spec.required_capabilities {
                if !invocation
                    .capabilities
                    .iter()
                    .any(|granted| granted.covers(required, target.as_deref()))
                {
                    return ExecutionResult::Rejected(
                        RejectedResult::with_request(
                            RejectionReason::CapabilityDenied,
                            invocation.request_id,
                        )
                        .with_message(format!("missing capability: {}", required.description())),
                    );
                }
            }
        }
        if invocation.command_id.starts_with("theme.") {
            // Theme commands never touch buffers or the vault session;
            // their handlers need the facade-owned theme store.
            return crate::themes::execute_theme_command(self, &invocation);
        }
        if invocation.command_id.starts_with("settings.") {
            // Settings commands need the facade-owned settings store.
            return crate::settings_cmds::execute_settings_command(self, &invocation);
        }
        // Replays retain their original completion even after text or view
        // state advances. Capability and vault policy checks still apply.
        if spec.as_ref().is_some_and(|spec| spec.requires_write)
            && let Some(buffer) = invocation
                .args
                .get("buffer_id")
                .and_then(serde_json::Value::as_u64)
            && let Some(raw) = invocation.args.get("operation")
            && let Ok(operation) = crate::editor_commands::OperationArg::deserialize(raw)
            && let Ok(operation) = operation.decode(buffer)
            && let Some(receipt) = self.session.replay_editor_operation(&operation)
        {
            return self.convert_session_result(receipt, invocation.request_id);
        }
        if let Some(buffer_id) = invocation.preconditions.buffer_id {
            let revision = invocation.preconditions.expected_revision;
            // RFC-0011 T13: validate preconditions against the O(1) shared
            // snapshot — never materialize the discarded `String` the
            // serialized `BufferView` path would build.
            match self
                .session
                .shared_buffer_snapshot(BufferId::from(buffer_id), revision.map(Revision::new))
            {
                Ok(_) => {}
                Err(flavite_vault::session::BufferSnapshotError::NotFound(_)) => {
                    return ExecutionResult::Rejected(RejectedResult::with_request(
                        RejectionReason::BufferNotFound,
                        invocation.request_id,
                    ));
                }
                Err(flavite_vault::session::BufferSnapshotError::Stale { .. }) => {
                    return ExecutionResult::Rejected(RejectedResult::with_request(
                        RejectionReason::StaleRevision,
                        invocation.request_id,
                    ));
                }
            }
        }
        let requires_write = spec.as_ref().is_some_and(|spec| spec.requires_write)
            || invocation.preconditions.requires_write;
        // The write policy is a property of the opened vault, never of the
        // caller's preconditions (TD-17): a read-only vault rejects every
        // write-requiring command regardless of requested exceptions.
        if self.read_only && requires_write {
            return ExecutionResult::Rejected(RejectedResult::with_request(
                RejectionReason::ReadOnly,
                invocation.request_id,
            ));
        }
        // RFC-0006 S07/D-09: read-only vaults can Find/search/preview under
        // the read budget but cannot persist a vault-local replacement
        // preview; they receive a non-applicable device-local inspection
        // report. `replace.preview` is ReadNotes, so the write gate above
        // does not apply — it is refused here explicitly.
        if self.read_only && invocation.command_id == "replace.preview" {
            return ExecutionResult::Local(LocalResult::Error(LocalError::with_request(
                "read_only_non_applicable",
                "this vault is read-only: the replacement preview cannot be persisted here; inspection results are non-applicable device-local reports",
                invocation.request_id,
            )));
        }
        let result = self.dispatch_command(&invocation);

        // Convert SessionResult to ExecutionResult
        match result {
            Ok(session_result) => {
                self.convert_session_result(session_result, invocation.request_id)
            }
            Err(error) => {
                let (reason, message) = match error {
                    CommandDispatchError::Unavailable(message) => {
                        (RejectionReason::Unavailable, message)
                    }
                    CommandDispatchError::InvalidArgs(message)
                    | CommandDispatchError::Handler(message) => {
                        (RejectionReason::InvalidArgs, message)
                    }
                    CommandDispatchError::PayloadTooLarge { observed, limit } => (
                        RejectionReason::InvalidArgs,
                        format!(
                            "command payload of {observed} bytes exceeds the {} KiB ({limit}-byte) ceiling",
                            limit / 1024
                        ),
                    ),
                };
                ExecutionResult::Rejected(
                    RejectedResult::with_request(reason, invocation.request_id)
                        .with_message(message),
                )
            }
        }
    }

    pub(super) fn command_target(&self, invocation: &Invocation) -> Option<PathBuf> {
        let actual_source = match invocation.command_id {
            "link.prepare" | "link.prepare_remove" => invocation
                .args
                .get("source")
                .and_then(|source| source.get("buffer_id"))
                .and_then(serde_json::Value::as_u64)
                .map(BufferId::from),
            "property.set"
            | "task.toggle"
            | "apply_edits"
            | "buffer.undo"
            | "buffer.seal_undo_group"
            | "buffer.history_page"
            | "buffer.restore_state"
            | "buffer.redo"
            | "note.convert_encoding"
            | "text.apply_replace"
            | "editor.type"
            | "editor.backspace"
            | "editor.forward_delete"
            | "editor.newline"
            | "editor.delete"
            | "editor.change"
            | "editor.cut"
            | "editor.paste"
            | "editor.open_above"
            | "editor.open_below"
            | "editor.copy"
            | "editor.keep_primary"
            | "editor.collapse"
            | "editor.clear_selection"
            | "editor.select_word"
            | "editor.select_line"
            | "editor.insert_start"
            | "editor.insert_end"
            | "editor.insert_line_start"
            | "editor.insert_line_end"
            | "editor.toggle_caret"
            | "editor.move"
            | "editor.find_char"
            | "editor.add_caret_above"
            | "editor.add_caret_below"
            | "editor.rotate_primary"
            | "editor.flip_selections"
            | "editor.trim_selections"
            | "editor.invert_selections"
            | "editor.select_matches"
            | "editor.split_selection"
            | "editor.issue_operation"
            | "editor.cancel_operation" => invocation
                .args
                .get("buffer_id")
                .and_then(serde_json::Value::as_u64)
                .map(BufferId::from),
            "link.insert" | "link.remove" => {
                serde_json::from_value::<crate::links::LinkInsertArgs>(invocation.args.clone())
                    .ok()
                    .and_then(|args| {
                        self.session.link_plan_source(
                            flavite_vault::link::LinkIntent {
                                client: flavite_vault::link::ClientToken(args.intent.client),
                                sequence: args.intent.sequence,
                            },
                            args.plan_id,
                        )
                    })
            }
            _ => None,
        };
        if matches!(
            invocation.command_id,
            "link.prepare"
                | "link.prepare_remove"
                | "link.insert"
                | "link.remove"
                | "property.set"
                | "task.toggle"
                | "apply_edits"
                | "buffer.undo"
                | "buffer.seal_undo_group"
                | "buffer.history_page"
                | "buffer.restore_state"
                | "buffer.redo"
                | "note.convert_encoding"
                | "text.apply_replace"
                | "editor.type"
                | "editor.backspace"
                | "editor.forward_delete"
                | "editor.newline"
                | "editor.delete"
                | "editor.change"
                | "editor.cut"
                | "editor.paste"
                | "editor.open_above"
                | "editor.open_below"
                | "editor.copy"
                | "editor.keep_primary"
                | "editor.collapse"
                | "editor.clear_selection"
                | "editor.select_word"
                | "editor.select_line"
                | "editor.insert_start"
                | "editor.insert_end"
                | "editor.insert_line_start"
                | "editor.insert_line_end"
                | "editor.toggle_caret"
                | "editor.move"
                | "editor.find_char"
                | "editor.add_caret_above"
                | "editor.add_caret_below"
                | "editor.rotate_primary"
                | "editor.flip_selections"
                | "editor.trim_selections"
                | "editor.invert_selections"
                | "editor.select_matches"
                | "editor.split_selection"
                | "editor.issue_operation"
                | "editor.cancel_operation"
        ) {
            return actual_source.and_then(|id| self.session.buffer_path(id));
        }

        let path = invocation.args.as_str().map(PathBuf::from).or_else(|| {
            invocation
                .args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        });
        path.or_else(|| {
            invocation.preconditions.buffer_id.and_then(|buffer| {
                self.get_buffer_view(
                    BufferId::from(buffer),
                    invocation
                        .preconditions
                        .expected_revision
                        .map(Revision::new),
                )
                .ok()
                .map(|view| view.path)
            })
        })
    }

    /// Dispatch a command to the appropriate handler.
    pub(super) fn dispatch_command(
        &self,
        invocation: &Invocation,
    ) -> Result<SessionResult, CommandDispatchError> {
        self.command_registry.dispatch(&self.session, invocation)
    }

    /// Convert a SessionResult to an ExecutionResult.
    pub(super) fn convert_session_result(
        &self,
        result: SessionResult,
        request_id: RequestId,
    ) -> ExecutionResult {
        let command_id = match &result {
            SessionResult::Success(crate::session::CommandResult::NoteOpened { .. }) => "note.open",
            SessionResult::Success(crate::session::CommandResult::NoteCreated { .. }) => {
                "note.create"
            }
            SessionResult::Success(crate::session::CommandResult::NoteHistory { .. }) => {
                "note.history"
            }
            SessionResult::Success(crate::session::CommandResult::HistoryRestored { .. }) => {
                "note.restore_history"
            }
            SessionResult::Success(crate::session::CommandResult::NoteClosed) => "note.close",
            SessionResult::Success(crate::session::CommandResult::EditsApplied { .. }) => {
                "apply_edits"
            }
            SessionResult::Success(crate::session::CommandResult::OperationIssued { .. }) => {
                "editor.issue_operation"
            }
            SessionResult::Success(crate::session::CommandResult::OperationCancelled {
                ..
            }) => "editor.cancel_operation",
            SessionResult::Success(crate::session::CommandResult::SelectionsChanged { .. }) => {
                "editor.selections_changed"
            }
            SessionResult::Success(crate::session::CommandResult::TextCopied { .. }) => {
                "editor.copy"
            }
            SessionResult::Success(crate::session::CommandResult::LinkPrepared { .. }) => {
                "link.prepare"
            }
            SessionResult::Success(crate::session::CommandResult::LinkInserted { .. }) => {
                "link.insert"
            }
            SessionResult::LinkRejected { .. } => "link.insert",
            SessionResult::Success(crate::session::CommandResult::NoteSaved { .. }) => "note.save",
            SessionResult::Success(crate::session::CommandResult::ReconcileComplete { .. }) => {
                "vault.reconcile"
            }
            SessionResult::Success(crate::session::CommandResult::NoteRenamed { .. }) => {
                "note.rename"
            }
            SessionResult::Success(crate::session::CommandResult::UndoGroupSealed { .. }) => {
                "buffer.seal_undo_group"
            }
            SessionResult::Success(crate::session::CommandResult::EditingHistory { .. }) => {
                "buffer.history_page"
            }
            SessionResult::Success(crate::session::CommandResult::EditingStateRestored {
                ..
            }) => "buffer.restore_state",
            SessionResult::Success(crate::session::CommandResult::UndoPerformed { .. }) => {
                "buffer.undo"
            }
            SessionResult::Success(crate::session::CommandResult::RedoPerformed { .. }) => {
                "buffer.redo"
            }
            SessionResult::Success(crate::session::CommandResult::ConflictResolved) => {
                "conflict.resolve"
            }
            SessionResult::Success(crate::session::CommandResult::RecoveryRestored { .. }) => {
                "recovery.restore"
            }
            SessionResult::Success(crate::session::CommandResult::RecoveryFlushed { .. }) => {
                "recovery.flush"
            }
            SessionResult::Success(crate::session::CommandResult::EditsDiscarded { .. }) => {
                "note.discard_edits"
            }
            SessionResult::Success(crate::session::CommandResult::EncodingReopened { .. }) => {
                "note.reopen_encoding"
            }
            SessionResult::Success(crate::session::CommandResult::EncodingConverted { .. }) => {
                "note.convert_encoding"
            }
            SessionResult::Success(crate::session::CommandResult::ReplacePrepared { .. }) => {
                "text.prepare_replace"
            }
            SessionResult::Success(crate::session::CommandResult::ReplacePlan { .. }) => {
                "text.replace_plan"
            }
            SessionResult::Success(crate::session::CommandResult::Found { .. }) => "text.find",
            SessionResult::Success(crate::session::CommandResult::MatchesCollected { .. }) => {
                "editor.select_matches"
            }
            SessionResult::Success(crate::session::CommandResult::KeepMatchingCollected {
                ..
            }) => "editor.keep_matching",
            SessionResult::Success(
                crate::session::CommandResult::SelectionCollectionCancelled { .. },
            ) => "editor.cancel_selection",
            SessionResult::Success(crate::session::CommandResult::SourceFindStarted { .. }) => {
                "source_find.start"
            }
            SessionResult::Success(crate::session::CommandResult::SourceFindPaged { .. }) => {
                "source_find.page"
            }
            SessionResult::Success(crate::session::CommandResult::ReplacePreviewClosed) => {
                "replace.preview_close"
            }
            SessionResult::Success(crate::session::CommandResult::SourceFindClosed) => {
                "source_find.close"
            }
            SessionResult::Success(crate::session::CommandResult::ReplacePreviewSealed {
                ..
            }) => "replace.preview",
            SessionResult::Success(crate::session::CommandResult::ReplaceSelected { .. }) => {
                "replace.select"
            }
            SessionResult::Success(crate::session::CommandResult::ReplaceStatus { .. }) => {
                "replace.status"
            }
            SessionResult::Success(crate::session::CommandResult::ReplaceJobFinished {
                ..
            }) => "replace.apply",
            SessionResult::Success(crate::session::CommandResult::ReplaceCancelled { .. }) => {
                "replace.cancel"
            }
            SessionResult::Success(crate::session::CommandResult::ReplaceJobStatus { .. }) => {
                "replace.job_status"
            }
            SessionResult::MergeReady { .. }
            | SessionResult::Conflict { .. }
            | SessionResult::ActionRequired { .. } => "conflict.resolve",
            SessionResult::Pending { .. }
            | SessionResult::Busy
            | SessionResult::StaleRevision { .. }
            | SessionResult::Superseded { .. }
            | SessionResult::Error { .. }
            | SessionResult::HistoryLimitExceeded { .. } => "",
        };
        match result {
            SessionResult::Success(cmd_result) => {
                let data = match cmd_result {
                    crate::session::CommandResult::NoteOpened {
                        buffer_id,
                        revision,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                        })
                    }
                    crate::session::CommandResult::LinkPrepared { prepared } => {
                        serde_json::json!({
                            "plan_id": prepared.plan_id.to_string(),
                            "expires_in_ms": prepared.expires_in_ms,
                            "serialized_link": prepared.serialized_link,
                            "target_display": prepared.target_display,
                            "target_path": prepared.target_path,
                            "validated_epoch": prepared.validated_epoch,
                            "validated_generation": prepared.validated_generation,
                            "source": {
                                "buffer_id": prepared.source.buffer_id,
                                "revision": prepared.source.revision,
                                "caret": prepared.source.caret,
                            },
                            "requires_confirmation": prepared.requires_confirmation,
                        })
                    }
                    crate::session::CommandResult::LinkInserted {
                        buffer_id,
                        new_revision,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": new_revision.as_u64(),
                        })
                    }
                    crate::session::CommandResult::NoteClosed => serde_json::Value::Null,
                    crate::session::CommandResult::NoteCreated {
                        buffer_id,
                        revision,
                        path,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "path": path,
                        })
                    }
                    crate::session::CommandResult::NoteHistory { path, entries } => {
                        serde_json::json!({
                            "path": path,
                            "entries": entries
                                .into_iter()
                                .map(|entry| serde_json::json!({
                                    "hash": entry.hash,
                                    "timestamp_secs": entry.timestamp_secs,
                                    "reason": entry.reason.as_str(),
                                    "pins": entry.pins,
                                }))
                                .collect::<Vec<_>>(),
                        })
                    }
                    crate::session::CommandResult::HistoryRestored {
                        buffer_id,
                        new_revision,
                        movement,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": new_revision.as_u64(), "movement":movement,
                        })
                    }
                    crate::session::CommandResult::EditsApplied {
                        buffer_id,
                        new_revision,
                        movement,
                        after_selections,
                        unit,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": new_revision.as_u64(),
                            "movement": movement,
                            "after_selections": after_selections,
                            "unit": unit.map(|u| u.display()),
                        })
                    }
                    crate::session::CommandResult::OperationIssued {
                        buffer_id,
                        operation,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "operation": {
                                "revision": operation.revision,
                                "view": operation.view.map(|view| serde_json::json!({"view":format!("{:032x}",view.view),"incarnation":view.incarnation,"selection_version":view.selection_version})),
                                "buffer_incarnation": operation.buffer_incarnation,
                                "sequence": operation.sequence,
                                "ticket": hex::encode(operation.ticket.to_be_bytes()),
                            },
                        })
                    }
                    crate::session::CommandResult::OperationCancelled {
                        buffer_id,
                        operation,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "cancelled": true,
                            "operation": {
                                "revision": operation.revision,
                                "view": operation.view.map(|view| serde_json::json!({"view":format!("{:032x}",view.view),"incarnation":view.incarnation,"selection_version":view.selection_version})),
                                "buffer_incarnation": operation.buffer_incarnation,
                                "sequence": operation.sequence,
                                "ticket": hex::encode(operation.ticket.to_be_bytes()),
                            },
                        })
                    }
                    crate::session::CommandResult::SelectionsChanged {
                        buffer_id,
                        revision,
                        selections,
                        primary,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "selections": selections,
                            "primary": primary,
                        })
                    }
                    crate::session::CommandResult::TextCopied {
                        buffer_id,
                        revision,
                        text,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "text": text,
                        })
                    }
                    crate::session::CommandResult::NoteSaved {
                        buffer_id,
                        saved_revision,
                        path,
                        hash,
                        epoch,
                        generation,
                    } => {
                        serde_json::json!({
                            "path": path.to_string_lossy(),
                            "buffer_id": buffer_id.as_u64(),
                            "saved_revision": saved_revision.as_u64(),
                            "hash": hex::encode(hash),
                            "epoch": epoch,
                            "generation": generation,
                        })
                    }
                    crate::session::CommandResult::ReconcileComplete { summary } => {
                        serde_json::json!({
                            "added": summary.added,
                            "changed": summary.changed,
                            "removed": summary.removed,
                        })
                    }
                    crate::session::CommandResult::NoteRenamed { txn_id, from, to } => {
                        serde_json::json!({
                            "txn_id": txn_id,
                            "from": from.to_string_lossy(),
                            "to": to.to_string_lossy(),
                        })
                    }
                    crate::session::CommandResult::UndoGroupSealed {
                        buffer_id,
                        revision,
                    } => serde_json::json!({
                        "buffer_id": buffer_id.as_u64(), "revision": revision.as_u64(),
                    }),
                    crate::session::CommandResult::EditingHistory {
                        buffer_id,
                        revision,
                        page,
                    } => serde_json::json!({
                        "buffer_id": buffer_id.as_u64(), "revision": revision.as_u64(), "page": page,
                    }),
                    crate::session::CommandResult::EditingStateRestored {
                        buffer_id,
                        revision,
                        movement,
                    } => serde_json::json!({
                        "buffer_id": buffer_id.as_u64(), "revision": revision.as_u64(), "movement": movement,
                    }),
                    crate::session::CommandResult::UndoPerformed {
                        buffer_id,
                        new_revision,
                        movement,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": new_revision.as_u64(),
                            "movement": movement,
                        })
                    }
                    crate::session::CommandResult::RedoPerformed {
                        buffer_id,
                        new_revision,
                        movement,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": new_revision.as_u64(),
                            "movement": movement,
                        })
                    }
                    crate::session::CommandResult::ConflictResolved => serde_json::Value::Null,
                    crate::session::CommandResult::RecoveryRestored {
                        buffer_id,
                        revision,
                    }
                    | crate::session::CommandResult::RecoveryFlushed {
                        buffer_id,
                        revision,
                        ..
                    } => serde_json::json!({
                        "buffer_id": buffer_id.as_u64(),
                        "revision": revision.as_u64(),
                    }),
                    crate::session::CommandResult::EncodingReopened {
                        buffer_id,
                        revision,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                        })
                    }
                    crate::session::CommandResult::EncodingConverted {
                        buffer_id,
                        new_revision,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": new_revision.as_u64(),
                        })
                    }
                    crate::session::CommandResult::ReplacePrepared {
                        plan_id,
                        match_count,
                        expires_in_ms,
                    } => {
                        serde_json::json!({
                            "plan_id": crate::text_edit::encode_plan_id(plan_id),
                            "match_count": match_count,
                            "expires_in_ms": expires_in_ms,
                        })
                    }
                    crate::session::CommandResult::Found {
                        buffer_id,
                        revision,
                        spans,
                        offset,
                        total_matches,
                        next_offset,
                        truncated,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "spans": spans
                                .into_iter()
                                .map(|(start, end)| [start, end])
                                .collect::<Vec<[u64; 2]>>(),
                            "offset": offset,
                            "total_matches": total_matches,
                            "next_offset": next_offset,
                            "truncated": truncated,
                        })
                    }
                    crate::session::CommandResult::ReplacePlan {
                        buffer_id,
                        revision,
                        match_count,
                        output_len,
                        ops,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "match_count": match_count,
                            "output_len": output_len,
                            "ops": ops
                                .into_iter()
                                .map(|(start, end, replacement)| serde_json::json!([start, end, replacement]))
                                .collect::<Vec<_>>(),
                        })
                    }
                    crate::session::CommandResult::MatchesCollected {
                        buffer_id,
                        revision,
                        spans,
                        total_matches,
                        zero_width_count,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "spans": spans
                                .into_iter()
                                .map(|(start, end)| [start, end])
                                .collect::<Vec<[u64; 2]>>(),
                            "total_matches": total_matches,
                            "zero_width_count": zero_width_count,
                        })
                    }
                    crate::session::CommandResult::KeepMatchingCollected {
                        buffer_id,
                        revision,
                        selection_indices,
                        match_count,
                    } => {
                        serde_json::json!({
                            "buffer_id": buffer_id.as_u64(),
                            "revision": revision.as_u64(),
                            "selection_indices": selection_indices,
                            "match_count": match_count,
                        })
                    }
                    crate::session::CommandResult::SelectionCollectionCancelled { request_id } => {
                        serde_json::json!({
                            "cancelled": true,
                            "request_id": request_id,
                        })
                    }
                    crate::session::CommandResult::SourceFindStarted {
                        finder_id,
                        scope,
                        truncated_scope,
                        total_notes,
                        total_matches,
                        exclusions,
                        page,
                    } => {
                        serde_json::json!({
                            "finder_id": crate::replace::encode_id(finder_id),
                            "snapshot": {
                                "epoch": scope.epoch,
                                "generation": scope.generation,
                            },
                            "truncated_scope": truncated_scope,
                            "total_notes": total_notes,
                            "total_matches": total_matches,
                            "exclusions": exclusions
                                .into_iter()
                                .map(|exclusion| serde_json::json!({
                                    "path": exclusion.path,
                                    "reason": crate::replace::exclusion_reason_str(exclusion.reason),
                                }))
                                .collect::<Vec<_>>(),
                            "page": crate::replace::find_page_json(&page),
                        })
                    }
                    crate::session::CommandResult::SourceFindPaged { finder_id, page } => {
                        serde_json::json!({
                            "finder_id": crate::replace::encode_id(finder_id),
                            "page": crate::replace::find_page_json(&page),
                        })
                    }
                    crate::session::CommandResult::SourceFindClosed
                    | crate::session::CommandResult::ReplacePreviewClosed => {
                        serde_json::Value::Null
                    }
                    crate::session::CommandResult::ReplacePreviewSealed {
                        preview_id,
                        manifest,
                    } => serde_json::json!({
                        "preview_id": crate::replace::encode_id(preview_id),
                        "plan": crate::replace::preview_plan_json(&manifest),
                        "page": crate::replace::preview_page_json(&manifest, 0, 50),
                    }),
                    crate::session::CommandResult::ReplaceSelected {
                        selection_revision,
                        selection_digest,
                    } => serde_json::json!({
                        "selection_revision": selection_revision,
                        "selection_digest": selection_digest,
                    }),
                    crate::session::CommandResult::ReplaceStatus {
                        preview_id,
                        manifest,
                    } => serde_json::json!({
                        "preview_id": crate::replace::encode_id(preview_id),
                        "plan": crate::replace::preview_plan_json(&manifest),
                        "page": crate::replace::preview_page_json(&manifest, 0, 200),
                    }),
                    crate::session::CommandResult::ReplaceJobFinished {
                        job_id,
                        phase,
                        totals,
                    } => serde_json::json!({
                        "job_id": crate::replace::encode_id(job_id),
                        "status": crate::replace::job_status_json(phase, &totals),
                    }),
                    crate::session::CommandResult::ReplaceCancelled { job_id } => {
                        serde_json::json!({ "job_id": crate::replace::encode_id(job_id) })
                    }
                    crate::session::CommandResult::ReplaceJobStatus {
                        job_id,
                        phase,
                        totals,
                        selection_revision,
                        selected_items,
                    } => serde_json::json!({
                        "job_id": crate::replace::encode_id(job_id),
                        "selection_revision": selection_revision,
                        "selected_items": selected_items,
                        "status": crate::replace::job_status_json(phase, &totals),
                    }),
                    crate::session::CommandResult::EditsDiscarded { buffer_id } => {
                        serde_json::json!({ "buffer_id": buffer_id.as_u64() })
                    }
                };
                ExecutionResult::Local(LocalResult::Success(LocalSuccess::with_command(
                    request_id, command_id, data,
                )))
            }
            SessionResult::Pending {
                request_id: session_id,
            } => {
                self.operation_ids
                    .lock_recovering()
                    .insert(session_id, request_id);
                self.pending_requests.lock_recovering().insert(request_id);
                ExecutionResult::Pending { request_id }
            }
            SessionResult::Busy => ExecutionResult::Rejected(
                RejectedResult::with_request(RejectionReason::Busy, request_id)
                    .with_message("operation queue is at capacity"),
            ),
            SessionResult::StaleRevision {
                buffer_id,
                expected,
                actual,
            } => ExecutionResult::Rejected(
                RejectedResult::with_request(RejectionReason::StaleRevision, request_id)
                    .with_message(format!(
                        "buffer {} has revision {}; command expected {}",
                        buffer_id.as_u64(),
                        actual.as_u64(),
                        expected.as_u64()
                    )),
            ),
            SessionResult::Error { message } => ExecutionResult::Local(LocalResult::Error(
                LocalError::with_request("session_error", message, request_id),
            )),
            SessionResult::HistoryLimitExceeded {
                buffer_id: _,
                needed,
                budget,
                busiest_buffer,
            } => {
                let message = match busiest_buffer {
                    Some(busy) => format!(
                        "History memory budget exceeded app-wide: this edit needs ~{needed} bytes; the app-wide limit is {budget} bytes (buffer {} uses the most history). Save or close notes to free history memory.",
                        busy.as_u64()
                    ),
                    None => format!(
                        "History memory budget exceeded: this edit needs ~{needed} bytes; the limit is {budget} bytes. Reduce or save the note to free history memory."
                    ),
                };
                ExecutionResult::Local(LocalResult::Error(LocalError::with_request(
                    "history-limit-exceeded",
                    message,
                    request_id,
                )))
            }
            SessionResult::LinkRejected { reason } => ExecutionResult::Local(LocalResult::Error(
                LocalError::with_request(reason.code(), reason.repair_action(), request_id),
            )),
            SessionResult::Conflict { path } => {
                ExecutionResult::Local(LocalResult::Error(LocalError::with_request(
                    "conflict",
                    format!("Conflict detected: {}", path.to_string_lossy()),
                    request_id,
                )))
            }
            SessionResult::MergeReady {
                path,
                buffer_id,
                revision,
                disk_hash,
                result,
            } => {
                let data = serde_json::json!({
                    "path": path.to_string_lossy(),
                    "buffer_id": buffer_id,
                    "revision": revision,
                    "disk_hash": hex::encode(disk_hash),
                    "merged": result.merged,
                    "conflicts": result.conflicts.iter().map(|conflict| {
                        serde_json::json!({
                            "base_start_line": conflict.base_start_line,
                            "base_end_line": conflict.base_end_line,
                            "mine": conflict.mine,
                            "theirs": conflict.theirs,
                        })
                    }).collect::<Vec<_>>(),
                });
                ExecutionResult::Local(LocalResult::Success(LocalSuccess::with_command(
                    request_id, command_id, data,
                )))
            }
            SessionResult::ActionRequired { code, data } => ExecutionResult::ActionRequired {
                request_id,
                code: code.to_string(),
                data: data.map(serde_json::Value::String),
            },
            SessionResult::Superseded { by_request, .. } => {
                let by_request = self
                    .operation_ids
                    .lock_recovering()
                    .get(&by_request)
                    .copied()
                    .unwrap_or(by_request);
                ExecutionResult::Superseded {
                    request_id,
                    by_request,
                }
            }
        }
    }
}
