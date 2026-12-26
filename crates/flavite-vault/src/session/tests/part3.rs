use super::*;

#[test]
fn session_detects_external_save_conflict_and_supports_merge_reload_and_save_as() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let buffer_id = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected opened note, got {other:?}"),
    };
    let revision = session
        .buffer_manager()
        .lock()
        .unwrap()
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .revision();
    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision,
            ops: vec![EditOp::new(
                Span::new(TextByte(5), TextByte(5)),
                " mine".into()
            )],
            undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
            editor: None,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(revision),
                    None
                )
                .expect("fixture activation"),
            unit: None,
        }),
        SessionResult::Success(_)
    ));

    fs.remove(&path).unwrap();
    fs.write_new(&path, b"hello theirs").unwrap();
    let saved = save_to_terminal(&session, path.clone());
    assert!(matches!(saved, SessionResult::Conflict { .. }), "{saved:?}");
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::Merge,
        }),
        SessionResult::MergeReady { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::SaveAs {
                new_path: session.identity.root.join("copy.md"),
            },
        }),
        SessionResult::ActionRequired {
            code: "save-as-confirm",
            ..
        }
    ));
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::Reload,
        }),
        SessionResult::Success(CommandResult::ConflictResolved)
    ));
    assert_eq!(
        session
            .buffer_manager()
            .lock()
            .unwrap()
            .get_buffer_by_id(buffer_id)
            .unwrap()
            .model()
            .try_to_source_bytes()
            .unwrap(),
        b"hello theirs"
    );
}

#[test]
fn session_restores_then_discards_note_keyed_recovery() {
    let (mut session, _fs, temp) = test_session();
    let path = session.identity.root.join("note.md");
    let buffer_id = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected opened note, got {other:?}"),
    };
    session
        .buffer_manager()
        .lock()
        .unwrap()
        .get_buffer_by_id_mut(buffer_id)
        .unwrap()
        .apply_local_edit(EditOp::new(
            Span::new(TextByte(5), TextByte(5)),
            " recovered".into(),
        ));

    let recovery_dir = temp.path().join("recovery");
    let mut writer = RecoveryWriter::new(RecoveryConfig::new("test".into(), recovery_dir, 0));
    let recovery_file = flavite_buffer::RecoveryFile::from_buffer(
        session
            .buffer_manager()
            .lock()
            .unwrap()
            .get_buffer_by_id(buffer_id)
            .unwrap(),
        0,
        false,
    );
    writer.write_snapshot_now(b"note.md", recovery_file);
    session.recovery_writer = Some(Arc::new(Mutex::new(writer)));

    assert!(matches!(
        session.execute(SessionCommand::RestoreRecovery { path: path.clone() }),
        SessionResult::Success(CommandResult::RecoveryRestored { .. })
    ));
    assert_eq!(
        session
            .buffer_manager()
            .lock()
            .unwrap()
            .get_buffer_by_id(buffer_id)
            .unwrap()
            .model()
            .try_to_source_bytes()
            .unwrap(),
        b"hello recovered"
    );
    assert!(matches!(
        session.execute(SessionCommand::DiscardRecovery { path: path.clone() }),
        SessionResult::Success(CommandResult::ConflictResolved)
    ));
    assert!(matches!(
        session.execute(SessionCommand::DiscardRecovery { path }),
        SessionResult::Error { .. }
    ));
}

#[test]
fn session_handles_absent_notes_stale_edits_and_empty_undo_redo() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("new.md");
    let buffer_id = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected opened absent note, got {other:?}"),
    };
    let revision = session
        .buffer_manager()
        .lock()
        .unwrap()
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .revision();
    assert!(matches!(
        session.execute(SessionCommand::Undo {
            buffer_id,
            revision,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(revision),
                    None
                )
                .expect("fixture activation"),
        }),
        SessionResult::Error { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::Redo {
            buffer_id,
            revision,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(revision),
                    None
                )
                .expect("fixture activation"),
        }),
        SessionResult::Error { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision: Revision::new(revision.as_u64() + 1),
            ops: vec![],
            undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
            editor: None,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(Revision::new(revision.as_u64() + 1)),
                    None
                )
                .expect("fixture activation"),
            unit: None,
        }),
        SessionResult::StaleRevision { .. }
    ));
    let request_id = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("save must be admitted asynchronously: {other:?}"),
    };
    assert!(matches!(
        session.wait_for_operation(request_id),
        SessionResult::Success(CommandResult::NoteSaved { .. })
    ));
    assert_eq!(fs.read_if_exists(&path).unwrap().unwrap(), b"");
    assert!(matches!(
        session.execute(SessionCommand::SaveNote {
            path: session.identity.root.join("closed.md")
        }),
        SessionResult::Error { .. }
    ));
}

#[test]
fn conflict_resolution_handles_missing_buffers_deleted_files_and_keep_mine() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::KeepMine,
        }),
        SessionResult::Error { .. }
    ));
    let buffer_id = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected opened note, got {other:?}"),
    };
    fs.remove(&path).unwrap();
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::Reload,
        }),
        SessionResult::ActionRequired {
            code: "file-deleted",
            ..
        }
    ));
    fs.write_new(&path, b"external").unwrap();
    let revision = session
        .buffer_manager()
        .lock()
        .unwrap()
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .revision();
    session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops: vec![EditOp::new(
            Span::new(TextByte(0), TextByte(0)),
            "mine ".into(),
        )],
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: session
            .issue_editor_operation(
                buffer_id,
                session
                    .shared_buffer_snapshot(buffer_id, None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(revision),
                None,
            )
            .expect("fixture activation"),
        unit: None,
    });
    session
        .buffer_manager()
        .lock()
        .unwrap()
        .get_buffer_by_id_mut(buffer_id)
        .unwrap()
        .check_external_change(b"theirs", DecodePolicy::Auto);
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::KeepMine,
        }),
        SessionResult::Success(CommandResult::ConflictResolved)
    ));
    assert_eq!(
        session
            .buffer_manager()
            .lock()
            .unwrap()
            .get_buffer_by_id(buffer_id)
            .unwrap()
            .state(),
        BufferState::Dirty
    );
}

#[test]
fn save_command_is_pending_until_disk_and_index_complete() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new("/vault/notes")).unwrap();
    fs.write_new(Path::new("/vault/notes/a.md"), b"# Base")
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("index.sqlite3");
    drop(flavite_index::open_or_init(&db_path).unwrap());
    let index = IndexActor::new(&db_path, 1).unwrap();
    let identity = VaultIdentity::new(Uuid::now_v7(), PathBuf::from("/vault"), vec![1, 2, 3, 4]);
    let actor = crate::actor::VaultActorBuilder::new()
        .with_fs(Box::new(fs.clone()) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(index)
        .build()
        .unwrap()
        .start()
        .unwrap();
    let session = Session::new(
        identity,
        actor.clone(),
        BufferManager::default(),
        PulseChannel::new(8),
        NoticeChannel::new(Duration::from_millis(10)),
        VaultConfig::default(),
    );
    let path = PathBuf::from("/vault/notes/a.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("unexpected open result: {other:?}"),
    };
    let applied = session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops: vec![EditOp::new(
            Span::new(TextByte(6), TextByte(6)),
            " edited".into(),
        )],
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: session
            .issue_editor_operation(
                buffer_id,
                session
                    .shared_buffer_snapshot(buffer_id, None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(revision),
                None,
            )
            .expect("fixture activation"),
        unit: None,
    });
    let new_revision = match applied {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        other => panic!("unexpected edit result: {other:?}"),
    };
    assert!(new_revision > revision);
    assert!(matches!(
        session.execute(SessionCommand::CloseNote {
            path: path.clone(),
            retain_recovery: false,
        }),
        SessionResult::ActionRequired {
            code: "dirty-buffer-close",
            ..
        }
    ));
    let request_id = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("save must be admitted asynchronously: {other:?}"),
    };
    assert!(matches!(
        session.wait_for_operation(request_id),
        SessionResult::Success(CommandResult::NoteSaved { .. })
    ));
    assert_eq!(
        actor.read_file(path.clone()).unwrap().unwrap(),
        b"# Base edited"
    );
    let current_revision = session
        .buffer_manager
        .lock()
        .unwrap()
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .revision();
    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision: current_revision,
            ops: vec![EditOp::new(
                Span::new(TextByte(13), TextByte(13)),
                " mine".into(),
            )],
            undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
            editor: None,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(current_revision),
                    None
                )
                .expect("fixture activation"),
            unit: None,
        }),
        SessionResult::Success(CommandResult::EditsApplied { .. })
    ));
    fs.remove(&path).unwrap();
    fs.write_new(&path, b"# External").unwrap();
    let (merge_revision, merge_disk_hash) = match session.prepare_merge(path.clone()) {
        SessionResult::MergeReady {
            buffer_id: preview_buffer,
            revision,
            disk_hash,
            result,
            ..
        } => {
            assert_eq!(preview_buffer, buffer_id);
            assert!(result.merged.is_none());
            (revision, disk_hash)
        }
        other => panic!("unexpected merge preview: {other:?}"),
    };
    assert!(matches!(
        session.execute(SessionCommand::ApplyMerge {
            path: path.clone(),
            buffer_id,
            revision: merge_revision,
            disk_hash: merge_disk_hash,
            merged_bytes: b"# Merged".to_vec(),
        }),
        SessionResult::Success(CommandResult::EditsApplied { .. })
    ));
    let merged_base = session
        .buffer_manager
        .lock()
        .unwrap()
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .base_bytes()
        .to_vec();
    assert_eq!(merged_base, b"# External");
    let merge_save_id = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("merged buffer save must be pending: {other:?}"),
    };
    assert!(matches!(
        session.wait_for_operation(merge_save_id),
        SessionResult::Success(CommandResult::NoteSaved { .. })
    ));
    assert_eq!(actor.read_file(path.clone()).unwrap().unwrap(), b"# Merged");
    assert!(matches!(
        session.execute(SessionCommand::CloseNote {
            path,
            retain_recovery: false,
        }),
        SessionResult::Success(CommandResult::NoteClosed)
    ));
    assert!(session.drain_operation_completions().is_empty());
}

#[test]
fn graph_buffer_watch_advertises_stamp_transitions() {
    // RFC-0005 S6 seam: the session watch is the handle the graph
    // service's debounced arm reads. The session's internal receiver
    // never actively waits, so a spy's recv deterministically gets the
    // next wake.
    let (session, _fs, _temp) = test_session();
    let watch = session.graph_buffer_watch();
    let version = session.graph_stamp_version();
    assert_eq!(watch.recv_timeout(Duration::from_millis(20)), None);

    let path = session.identity.root.join("note.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected open, got {other:?}"),
    };
    assert!(session.graph_stamp_version() > version, "open bumps");
    assert_eq!(
        watch.recv_timeout(Duration::from_secs(1)),
        Some(()),
        "open wakes"
    );

    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision,
            ops: vec![EditOp::new(Span::new(TextByte(5), TextByte(5)), "!".into())],
            undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
            editor: None,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(revision),
                    None
                )
                .expect("fixture activation"),
            unit: None,
        }),
        SessionResult::Success(CommandResult::EditsApplied { .. })
    ));
    assert_eq!(
        watch.recv_timeout(Duration::from_secs(1)),
        Some(()),
        "the edit wake lands inside the debounce window"
    );
}

#[test]
fn text_cancel_sets_the_flag_clears_pending_and_refuses_replays() {
    // FEUX-0002 E-11/R13: cancelling an in-flight collection marks it at
    // the source; the worker stops, the dispatch drops the outcome, and
    // no completion is ever recorded for the request.
    let (session, _fs, _temp) = test_session();
    let request_id = 7_777u64;
    let flag = Arc::new(AtomicBool::new(false));
    session.pending_text.lock_recovering().insert(request_id);
    session
        .text_cancels
        .lock_recovering()
        .insert(request_id, flag.clone());
    let result = session.execute(SessionCommand::TextCancel { request_id });
    match result {
        SessionResult::Success(CommandResult::SelectionCollectionCancelled { request_id: id }) => {
            assert_eq!(id, request_id)
        }
        other => panic!("the cancel must succeed: {other:?}"),
    }
    assert!(flag.load(Ordering::Acquire), "the worker flag is set");
    assert!(
        !session.pending_text.lock_recovering().contains(&request_id),
        "no completion is ever recorded"
    );
    // A replay before the marker dispatch is idempotent: the request
    // stays cancelled.
    assert!(matches!(
        session.execute(SessionCommand::TextCancel { request_id }),
        SessionResult::Success(
            CommandResult::SelectionCollectionCancelled {
                request_id: replayed
            }
        ) if replayed == request_id
    ));
    // Once the outcome channel is drained (dispatch removed the flag),
    // the request is terminal and a further cancel is a typed unknown.
    session.text_cancels.lock_recovering().remove(&request_id);
    assert!(matches!(
        session.execute(SessionCommand::TextCancel { request_id }),
        SessionResult::Error { .. }
    ));
    session.pump();
    assert!(
        session
            .drain_operation_completions()
            .iter()
            .all(|completion| completion.request_id != request_id),
        "a cancelled collection never delivers a completion"
    );
}

/// Apply `ops` as one `ApplyEdits` turn and return the new revision.
fn apply_edits_turn(
    session: &Session,
    buffer_id: BufferId,
    revision: Revision,
    ops: Vec<EditOp>,
) -> Revision {
    match session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops,
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: session
            .issue_editor_operation(buffer_id, revision, None)
            .expect("fixture activation"),
        unit: None,
    }) {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        result => panic!("edit failed: {result:?}"),
    }
}

/// Snapshot's `last_edit` must equal the hint derived from the model's
/// own transition ops (the rule the cache fill uses for undo/redo
/// transitions, which populate `last_transition_ops`).
fn assert_snapshot_hint_matches_model(session: &Session, buffer_id: BufferId, revision: Revision) {
    let snapshot = session
        .shared_buffer_snapshot(buffer_id, Some(revision))
        .unwrap();
    let ops = {
        let manager_arc = session.buffer_manager();
        let manager = manager_arc.lock().unwrap();
        manager
            .get_buffer_by_id(buffer_id)
            .unwrap()
            .model()
            .last_transition_ops()
            .to_vec()
    };
    assert_eq!(
        snapshot.last_edit,
        last_edit_hint(&ops),
        "snapshot hint must match the model's last transition ops"
    );
}

/// S7-T1: the revision-keyed snapshot hint is `None` on first open
/// (no transition), `Some` after a single edit and after undo/redo
/// (single merged op), and `None` for multi-op batches.
#[test]
fn shared_snapshot_last_edit_follows_transition_ops() {
    let (session, _fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        result => panic!("open failed: {result:?}"),
    };

    // First open: no transition ops → no hint.
    let snapshot = session
        .shared_buffer_snapshot(buffer_id, Some(revision))
        .unwrap();
    assert_eq!(snapshot.last_edit, None);

    // Single edit → one op → hint (forward applies are frozen by
    // `apply_edits` from the applied ops).
    let op = EditOp::new(Span::new(TextByte(2), TextByte(2)), "AB".into());
    let edited = apply_edits_turn(&session, buffer_id, revision, vec![op]);
    assert_eq!(
        session
            .shared_buffer_snapshot(buffer_id, Some(edited))
            .unwrap()
            .last_edit,
        Some(flavite_syntax::EditRange {
            start: 2,
            old_end: 2,
            new_end: 4,
        })
    );

    // Undo → single reverted op → hint again.
    let undone = match session.execute(SessionCommand::Undo {
        buffer_id,
        revision: edited,
        operation: session
            .issue_editor_operation(buffer_id, edited, None)
            .expect("fixture activation"),
    }) {
        SessionResult::Success(CommandResult::UndoPerformed { new_revision, .. }) => new_revision,
        result => panic!("undo failed: {result:?}"),
    };
    assert_snapshot_hint_matches_model(&session, buffer_id, undone);
    assert!(
        session
            .shared_buffer_snapshot(buffer_id, Some(undone))
            .unwrap()
            .last_edit
            .is_some()
    );

    // Redo → single reapplied op → hint again.
    let redone = match session.execute(SessionCommand::Redo {
        buffer_id,
        revision: undone,
        operation: session
            .issue_editor_operation(buffer_id, undone, None)
            .expect("fixture activation"),
    }) {
        SessionResult::Success(CommandResult::RedoPerformed { new_revision, .. }) => new_revision,
        result => panic!("redo failed: {result:?}"),
    };
    assert_snapshot_hint_matches_model(&session, buffer_id, redone);

    // Multi-op batch (replace-all shape) → no hint.
    let batch = vec![
        EditOp::new(Span::new(TextByte(0), TextByte(0)), "X".into()),
        EditOp::new(Span::new(TextByte(1), TextByte(1)), "Y".into()),
    ];
    let batched = apply_edits_turn(&session, buffer_id, redone, batch);
    assert_eq!(
        session
            .shared_buffer_snapshot(buffer_id, Some(batched))
            .unwrap()
            .last_edit,
        None,
        "multi-op batches must not produce a hint"
    );
}

/// The hint the model's own last-transition ops imply (the rule the
/// cache fill uses for undo/redo/restore transitions).
fn model_transition_hint(
    session: &Session,
    buffer_id: BufferId,
) -> Option<flavite_syntax::EditRange> {
    let manager_arc = session.buffer_manager();
    let manager = manager_arc.lock().unwrap();
    let ops = manager
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .model()
        .last_transition_ops()
        .to_vec();
    drop(manager);
    last_edit_hint(&ops)
}

/// RFC-0011 S3-T1 (D-11/FR-8): every state transition publishes an
/// O(1) immutable root into the shared snapshot slot. For each kind
/// (open, external reload, typing, undo, redo, structure patch, editing-
/// state restore) the slot holds the buffer's current revision, the
/// model's own chunk-tree root (pointer identity), the materialized
/// text, and the frozen hint.
#[test]
fn every_transition_publishes_the_model_root() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        result => panic!("open failed: {result:?}"),
    };

    /// The published slot must equal the buffer's live revision, text,
    /// root pointer, and expected hint.
    fn assert_published(
        session: &Session,
        buffer_id: BufferId,
        expected_text: &str,
        expected_hint: Option<flavite_syntax::EditRange>,
    ) {
        let (revision, model_root) = {
            let manager_arc = session.buffer_manager();
            let manager = manager_arc.lock().unwrap();
            let buffer = manager.get_buffer_by_id(buffer_id).unwrap();
            (
                buffer.revision(),
                Arc::clone(&buffer.model().version_state().root),
            )
        };
        let snapshot = session.shared_buffer_snapshot(buffer_id, None).unwrap();
        assert_eq!(snapshot.revision, revision, "slot revision is current");
        assert!(
            Arc::ptr_eq(snapshot.text.root(), &model_root),
            "slot must hold the model's own immutable root"
        );
        assert_eq!(
            snapshot.text.materialize().as_ref(),
            expected_text,
            "slot text matches the buffer"
        );
        assert_eq!(snapshot.last_edit, expected_hint, "frozen hint");
    }

    // First open: published, no hint.
    assert_published(&session, buffer_id, "hello", None);

    // External reload: the file changes behind the vault; the reconcile
    // scan emits the ExternalChange actor event, the pump applies it and
    // publishes hint-less (the source is not a session edit).
    let staged = path.with_extension("md.next");
    fs.write_new(&staged, b"external").unwrap();
    fs.rename_replace(&staged, &path).unwrap();
    let reconciled = session.execute(SessionCommand::Reconcile {
        scope: ReconcileScope::Single(path.clone()),
        mode: ReconcileMode::VerifyContent,
    });
    match reconciled {
        SessionResult::Pending { request_id } => {
            session.wait_for_operation(request_id);
        }
        SessionResult::Success(_) => {}
        result => panic!("reconcile failed: {result:?}"),
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        session.pump();
        let text = session
            .shared_buffer_snapshot(buffer_id, None)
            .unwrap()
            .text
            .materialize();
        if text.as_ref() == "external" {
            break;
        }
        assert!(Instant::now() < deadline, "external change never applied");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_published(&session, buffer_id, "external", None);

    // Typing (forward apply): hint derived from the applied op.
    let op = EditOp::new(Span::new(TextByte(8), TextByte(8)), "!".into());
    let hint = Some(flavite_syntax::EditRange {
        start: 8,
        old_end: 8,
        new_end: 9,
    });
    let edited = apply_edits_turn(&session, buffer_id, revision.next(), vec![op]);
    assert!(edited > revision);
    assert_published(&session, buffer_id, "external!", hint);

    // Undo → publish the reverted root.
    let undone = match session.execute(SessionCommand::Undo {
        buffer_id,
        revision: edited,
        operation: session
            .issue_editor_operation(buffer_id, edited, None)
            .expect("fixture activation"),
    }) {
        SessionResult::Success(CommandResult::UndoPerformed { new_revision, .. }) => new_revision,
        result => panic!("undo failed: {result:?}"),
    };
    let hint = model_transition_hint(&session, buffer_id);
    assert!(hint.is_some(), "undo of a single op must publish a hint");
    assert_published(&session, buffer_id, "external", hint);

    // Redo → publish the reapplied root.
    let redone = match session.execute(SessionCommand::Redo {
        buffer_id,
        revision: undone,
        operation: session
            .issue_editor_operation(buffer_id, undone, None)
            .expect("fixture activation"),
    }) {
        SessionResult::Success(CommandResult::RedoPerformed { new_revision, .. }) => new_revision,
        result => panic!("redo failed: {result:?}"),
    };
    let hint = model_transition_hint(&session, buffer_id);
    assert!(hint.is_some(), "redo of a single op must publish a hint");
    assert_published(&session, buffer_id, "external!", hint);

    // Structure patch (single-op structure-neutral transition).
    let patch = EditOp::new(Span::new(TextByte(0), TextByte(8)), "X".into());
    let patched = match session.apply_structure_patch(buffer_id, redone, patch) {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        result => panic!("structure patch failed: {result:?}"),
    };
    assert_published(
        &session,
        buffer_id,
        "X!",
        Some(flavite_syntax::EditRange {
            start: 0,
            old_end: 8,
            new_end: 1,
        }),
    );

    // Editing-state restore: undo the structure patch, then restore the
    // redo target through the history page — the restore path publishes.
    let undone2 = match session.execute(SessionCommand::Undo {
        buffer_id,
        revision: patched,
        operation: session
            .issue_editor_operation(buffer_id, patched, None)
            .expect("fixture activation"),
    }) {
        SessionResult::Success(CommandResult::UndoPerformed { new_revision, .. }) => new_revision,
        result => panic!("undo failed: {result:?}"),
    };
    let page = match session.execute(SessionCommand::EditingHistory {
        buffer_id,
        revision: undone2,
        cursor: None,
        limit: 10,
    }) {
        SessionResult::Success(CommandResult::EditingHistory { page, .. }) => page,
        result => panic!("history page failed: {result:?}"),
    };
    let redo_target = page.redo.expect("redo entry available").target;
    let restored = match session.execute(SessionCommand::RestoreEditingState {
        buffer_id,
        revision: undone2,
        target: redo_target,
        operation: session
            .issue_editor_operation(buffer_id, undone2, None)
            .expect("fixture activation"),
    }) {
        SessionResult::Success(CommandResult::EditingStateRestored { revision, .. }) => revision,
        result => panic!("restore failed: {result:?}"),
    };
    let hint = model_transition_hint(&session, buffer_id);
    assert_published(&session, buffer_id, "X!", hint);
    assert!(restored > undone2);
}
