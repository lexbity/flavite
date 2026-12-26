use super::*;

#[test]
fn host_clock_pump_autosaves_an_idle_dirty_revision() {
    let (mut session, fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    session.autosave_idle_interval = Duration::from_millis(5);
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected opened note, got {other:?}"),
    };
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
    std::thread::sleep(Duration::from_millis(10));
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        session.pump();
        if fs.read_if_exists(&path).unwrap().as_deref() == Some(b"hello!") {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("idle dirty revision was not autosaved by the Session clock pump");
}

fn rename_to_terminal(session: &Session, from: PathBuf, to: PathBuf) -> SessionResult {
    match session.execute(SessionCommand::RenameNote {
        from,
        to,
        strategy: Some(RenameStrategy::Rewrite),
    }) {
        SessionResult::Pending { request_id } => session.wait_for_operation(request_id),
        result => result,
    }
}

fn edit_append(session: &Session, buffer_id: BufferId, revision: Revision, suffix: &str) {
    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision,
            ops: vec![EditOp::new(
                Span::new(TextByte(5), TextByte(5)),
                suffix.into()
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
        SessionResult::Success(CommandResult::EditsApplied { .. })
    ));
}

#[test]
fn renamed_open_note_remains_savable() {
    let (session, fs, _temp) = test_session();
    let from = session.identity.root.join("note.md");
    let to = session.identity.root.join("renamed.md");
    let (buffer_id, revision) = match open_to_terminal(&session, from.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected open, got {other:?}"),
    };
    edit_append(&session, buffer_id, revision, "!");

    assert!(matches!(
        rename_to_terminal(&session, from.clone(), to.clone()),
        SessionResult::Success(CommandResult::NoteRenamed { .. })
    ));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && !session.is_open(&to) {
        session.pump();
        std::thread::sleep(Duration::from_millis(2));
    }
    // M2 paydown (bounded to loops in this file, S6): on exhaustion the
    // failure message carries the Session backlog, not just the bool.
    if !session.is_open(&to) {
        panic!(
            "renamed buffer never surfaced open; events={:?} notices={:?}",
            session.drain_events(),
            session.drain_notices()
        );
    }
    assert_eq!(session.get_buffer_id(&to), Some(buffer_id));
    let save_result = save_to_terminal(&session, to.clone());
    assert!(
        matches!(&save_result, SessionResult::Success(CommandResult::NoteSaved { path, .. }) if *path == to),
        "renamed note save failed: {save_result:?}"
    );
    assert_eq!(
        fs.read_if_exists(&to).unwrap().as_deref(),
        Some(&b"hello!"[..])
    );
}

#[test]
fn open_inbound_buffer_is_patched_as_one_journal_undo_and_cancelled_durably() {
    let (session, fs, _temp) = test_session();
    let source = session.identity.root.join("links.md");
    let from = session.identity.root.join("note.md");
    let to = session.identity.root.join("renamed.md");
    fs.write_new(&source, b"See [[note]] / [[note]] / [[other]]")
        .unwrap();
    let scan = session
        .actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap();
    scan.recv_timeout(Duration::from_secs(2)).unwrap();
    let (buffer_id, revision) = match open_to_terminal(&session, source.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected inbound buffer to open: {other:?}"),
    };

    let rename_result = rename_to_terminal(&session, from, to);
    assert!(
        matches!(
            rename_result.clone(),
            SessionResult::Success(CommandResult::NoteRenamed { .. })
        ),
        "rename failed: {rename_result:?}"
    );
    let current = session.buffer_manager.lock().unwrap();
    let buffer = current.get_buffer_by_id(buffer_id).unwrap();
    assert_eq!(buffer.text(), "See [[renamed]] / [[renamed]] / [[other]]");
    let patched_revision = buffer.revision();
    drop(current);

    let undo = session.execute(SessionCommand::Undo {
        buffer_id,
        revision: patched_revision,
        operation: session
            .issue_editor_operation(
                buffer_id,
                session
                    .shared_buffer_snapshot(buffer_id, None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(patched_revision),
                None,
            )
            .expect("fixture activation"),
    });
    assert!(
        matches!(
            undo,
            SessionResult::Success(CommandResult::UndoPerformed { .. })
        ),
        "{undo:?}"
    );
    assert!(matches!(
                session.execute(SessionCommand::Redo {
                    buffer_id,
                    revision: patched_revision.next(),
     operation: session.issue_editor_operation(buffer_id, session.shared_buffer_snapshot(buffer_id, None).map(|snapshot| snapshot.revision).unwrap_or(patched_revision.next()), None).expect("fixture activation"),
    }),
                SessionResult::Error { message } if message == "redo-after-cancel"
            ));
    let current = session.buffer_manager.lock().unwrap();
    assert_eq!(
        current.get_buffer_by_id(buffer_id).unwrap().text(),
        "See [[note]] / [[note]] / [[other]]"
    );
    drop(current);
    assert!(matches!(
        save_to_terminal(&session, source.clone()),
        SessionResult::Success(CommandResult::NoteSaved { .. })
    ));
    assert_eq!(
        fs.read_if_exists(&source).unwrap().unwrap(),
        b"See [[note]] / [[note]] / [[other]]"
    );
    let _ = revision;
}

/// C1 scoping proof: a journal patch memo must never cross buffers.
/// Both requests carry the same `(txn_id, item_id)` (the global-memo
/// bug: the second buffer gets the first buffer's memoized reply and is
/// never patched). On the per-buffer memo each buffer patches itself.
#[test]
fn journal_memo_is_scoped_per_buffer() {
    let (session, fs, _temp) = test_session();
    let path_a = session.identity.root.join("links-a.md");
    let path_b = session.identity.root.join("links-b.md");
    fs.write_new(&path_a, b"See [[note]] and [[other]].")
        .unwrap();
    fs.write_new(&path_b, b"Ref [[note]] here.").unwrap();
    let scan = session
        .actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap();
    scan.recv_timeout(Duration::from_secs(2)).unwrap();
    let a_id = match open_to_terminal(&session, path_a.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected buffer A to open: {other:?}"),
    };
    let b_id = match open_to_terminal(&session, path_b.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected buffer B to open: {other:?}"),
    };

    fn patch_state(
        session: &Session,
        buffer_id: flavite_buffer::revision::BufferId,
    ) -> (u64, [u8; 32], String) {
        let manager = session.buffer_manager.lock().unwrap();
        let buffer = manager.get_buffer_by_id(buffer_id).unwrap();
        (
            buffer.revision().as_u64(),
            *blake3::hash(buffer.base_bytes()).as_bytes(),
            buffer.text().to_string(),
        )
    }
    let request = |txn: &str,
                   item: u64,
                   buffer_id: flavite_buffer::revision::BufferId,
                   expected: u64,
                   hash: [u8; 32],
                   _base: &str,
                   patched: &str,
                   recovery: &[u8]| {
        let (reply, receipt) = crossbeam::channel::bounded(1);
        (
            crate::actor::ApplyBufferPatchRequest {
                txn_id: txn.to_owned(),
                item_id: item,
                kind: crate::journal::TransactionItemKind::Patch,
                buffer_id: buffer_id.as_u64(),
                expected_revision: expected,
                old_stem: "note".into(),
                new_stem: "renamed".into(),
                target_key: "note".into(),
                indexed_hash: hash,
                recovery_key: Some(recovery.to_vec()),
                new_base_bytes: patched.as_bytes().to_vec(),
                reply,
            },
            receipt,
        )
    };

    let (rev_a, hash_a, _text_a) = patch_state(&session, a_id);
    let (req_a, receipt_a) = request(
        "memo-scope",
        7,
        a_id,
        rev_a,
        hash_a,
        "See [[note]] and [[other]].",
        "See [[renamed]] and [[other]].",
        b"memo-scope-a",
    );
    session
        .actor
        .buffer_patch_sender_for_test()
        .send(req_a)
        .unwrap();
    session.pump();
    let reply_a = receipt_a.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(reply_a.is_ok(), "buffer A patch must succeed: {reply_a:?}");

    // Same (txn_id, item_id), different buffer: must patch B itself.
    let (rev_b, hash_b, _text_b) = patch_state(&session, b_id);
    let (req_b, receipt_b) = request(
        "memo-scope",
        7,
        b_id,
        rev_b,
        hash_b,
        "Ref [[note]] here.",
        "Ref [[renamed]] here.",
        b"memo-scope-b",
    );
    session
        .actor
        .buffer_patch_sender_for_test()
        .send(req_b)
        .unwrap();
    session.pump();
    let reply_b = receipt_b.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(reply_b.is_ok(), "buffer B patch must succeed: {reply_b:?}");
    assert_eq!(
        patch_state(&session, b_id).2,
        "Ref [[renamed]] here.",
        "a shared (txn_id, item_id) key must not mask buffer B's patch"
    );
    assert_eq!(
        patch_state(&session, a_id).2,
        "See [[renamed]] and [[other]].",
        "buffer A keeps its own patched text"
    );
}

/// S5/Q1 proof obligation — decided by test, not by assumption. Before
/// eviction a replayed `(txn_id, item_id)` MUST return the memoized
/// outcome without re-applying (FR-2); after FIFO-cap eviction the
/// replay MUST go through the actor's revision guard and come back as
/// an honest error with text and revision untouched. This is what makes
/// the FIFO cap safe to ship; if the final leg failed, the Q1 fallback
/// (reject-and-log) would activate instead of trusting eviction.
#[test]
fn journaled_patch_replay_is_memoized_then_safe_after_eviction() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("links.md");
    fs.write_new(&path, b"See [[note]] and [[other]].").unwrap();
    let scan = session
        .actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap();
    scan.recv_timeout(Duration::from_secs(2)).unwrap();
    let buffer_id = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected buffer to open: {other:?}"),
    };

    let state = |session: &Session| -> (u64, [u8; 32], String) {
        let manager = session.buffer_manager.lock().unwrap();
        let buffer = manager.get_buffer_by_id(buffer_id).unwrap();
        (
            buffer.revision().as_u64(),
            *blake3::hash(buffer.base_bytes()).as_bytes(),
            buffer.text().to_string(),
        )
    };

    // Capture the pristine pre-patch expectation once; every request
    // below carries it, exactly as a journal replay would.
    let (rev0, hash0, _text0) = state(&session);
    let make = || {
        let (tx, receipt) = crossbeam::channel::bounded(1);
        (
            crate::actor::ApplyBufferPatchRequest {
                txn_id: "memo-proof".into(),
                item_id: 9,
                kind: crate::journal::TransactionItemKind::Patch,
                buffer_id: buffer_id.as_u64(),
                expected_revision: rev0,
                old_stem: "note".into(),
                new_stem: "renamed".into(),
                target_key: "note".into(),
                indexed_hash: hash0,
                recovery_key: Some(b"memo-proof".to_vec()),
                new_base_bytes: b"See [[renamed]] and [[other]].".to_vec(),
                reply: tx,
            },
            receipt,
        )
    };
    let sender = session.actor.buffer_patch_sender_for_test();

    // 1) First application goes through the real patch path.
    let (req1, receipt1) = make();
    sender.send(req1).unwrap();
    session.pump();
    let reply1 = receipt1.recv_timeout(Duration::from_secs(2)).unwrap();
    let applied_revision = *reply1.as_ref().expect("first patch must succeed");
    assert_eq!(state(&session).2, "See [[renamed]] and [[other]].");
    assert_eq!(state(&session).0, applied_revision);

    // 2) FR-2: identical key replays the memoized outcome without
    //    re-applying. A re-apply here would hit the revision guard and
    //    return Err — the identical Ok proves the memo answered.
    for _ in 0..4 {
        let (req, receipt) = make();
        sender.send(req).unwrap();
        session.pump();
        let replay = receipt.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(replay, reply1, "replay must return the memoized outcome");
    }
    assert_eq!(state(&session).2, "See [[renamed]] and [[other]].");

    // 3) Evict the recorded key via the FIFO cap: push exactly
    //    JOURNAL_MEMO_CAP newer keys, the oldest (ours) must go, and the
    //    memo must respect its bound throughout (NFR-1 invariant).
    {
        let mut memos = session.journal_memos.lock_recovering();
        let memo = memos.entry(buffer_id).or_default();
        for i in 0..JOURNAL_MEMO_CAP {
            memo.memoize_applied((format!("evict-{i}"), i as u64), Ok(0));
            assert!(memo.applied.len() <= JOURNAL_MEMO_CAP);
            assert!(memo.order.len() <= JOURNAL_MEMO_CAP);
        }
        assert!(
            !memo.applied.contains_key(&("memo-proof".to_string(), 9u64)),
            "FIFO eviction must drop the oldest recorded key"
        );
    }

    // 4) Post-eviction replay: memo cold, patch re-attempted against the
    //    actor's revision guard — honest error, zero corruption, the
    //    revision did not advance, and no duplicated text.
    let (req3, receipt3) = make();
    sender.send(req3).unwrap();
    session.pump();
    let after_eviction = receipt3.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        after_eviction.is_err(),
        "evicted replay must not fabricate success: {after_eviction:?}"
    );
    let (rev_now, _, text_now) = state(&session);
    assert_eq!(
        text_now, "See [[renamed]] and [[other]].",
        "no duplicated patch text"
    );
    assert_eq!(
        rev_now, applied_revision,
        "replay must not advance the revision"
    );
}

/// NFR-1: per-buffer memo memory is bounded under sustained synthetic
/// load — `applied`, `cancelled`, and `order` never exceed the cap, the
/// newest entries survive, and buffers stay independent entries.
#[test]
fn memo_is_bounded_under_sustained_load() {
    let (session, _fs, _temp) = test_session();
    let hot = BufferId::new();
    for i in 0..(2 * JOURNAL_MEMO_CAP) {
        let key = (format!("txn-{i}"), i as u64);
        session.memo_insert(hot, key.clone(), Ok(i as u64));
        session.memo_cancel(hot, key);
    }
    let memos = session.journal_memos.lock_recovering();
    let memo = memos.get(&hot).expect("hot buffer memo exists");
    assert!(memo.order.len() <= JOURNAL_MEMO_CAP, "order cap");
    assert!(
        memo.applied.len() <= JOURNAL_MEMO_CAP,
        "applied cap: {}",
        memo.applied.len()
    );
    assert!(
        memo.cancelled.len() <= JOURNAL_MEMO_CAP,
        "cancelled cap: {}",
        memo.cancelled.len()
    );
    let newest = (
        format!("txn-{}", 2 * JOURNAL_MEMO_CAP - 1),
        (2 * JOURNAL_MEMO_CAP - 1) as u64,
    );
    assert!(
        memo.applied.contains_key(&newest),
        "FIFO keeps newest entries"
    );
    let oldest = ("txn-0".to_string(), 0u64);
    assert!(
        !memo.applied.contains_key(&oldest) && !memo.cancelled.contains(&oldest),
        "FIFO drops oldest from both substructures"
    );
}

/// Close tier (exact): `close_note` removes the buffer's whole memo —
/// the memo's lifetime is now provably the buffer's lifetime (FR-1).
#[test]
fn close_note_clears_the_buffer_memo() {
    let (session, _fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let buffer_id = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected buffer to open: {other:?}"),
    };
    session.memo_insert(buffer_id, ("txn-close".into(), 1), Ok(3));
    session.memo_cancel(buffer_id, ("txn-close".into(), 2));
    assert!(
        session
            .journal_memos
            .lock_recovering()
            .contains_key(&buffer_id)
    );

    let closed = session.execute(SessionCommand::CloseNote {
        path: path.clone(),
        retain_recovery: true,
    });
    assert!(
        matches!(closed, SessionResult::Success(CommandResult::NoteClosed)),
        "{closed:?}"
    );
    assert!(
        session
            .journal_memos
            .lock_recovering()
            .get(&buffer_id)
            .is_none(),
        "close_note must evict the buffer's journal memo (C1)"
    );
}

/// Cancel scope is the buffer that undid, not the journal key's global
/// neighborhood: a cancel recorded on one buffer can never make another
/// buffer's redo refuse (the false-positive latent in the former
/// ownerless set).
#[test]
fn cancelled_entries_are_scoped_to_their_buffer() {
    let (session, _fs, _temp) = test_session();
    let a = BufferId::new();
    let b = BufferId::new();
    let key = ("txn-shared".to_string(), 3u64);

    session.memo_cancel(a, key.clone());

    let memos = session.journal_memos.lock_recovering();
    assert!(
        memos
            .get(&a)
            .is_some_and(|memo| memo.cancelled.contains(&key))
    );
    assert!(
        memos
            .get(&b)
            .is_none_or(|memo| !memo.cancelled.contains(&key)),
        "cancel must never cross buffers"
    );
}

#[test]
fn alias_strategy_updates_open_buffer_and_appends_frontmatter() {
    let (session, fs, _temp) = test_session();
    let from = session.identity.root.join("note.md");
    let to = session.identity.root.join("renamed.md");
    let (buffer_id, _) = match open_to_terminal(&session, from.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected source buffer open: {other:?}"),
    };
    assert!(matches!(
        session.execute(SessionCommand::RenameNote {
            from,
            to: to.clone(),
            strategy: Some(RenameStrategy::Alias),
        }),
        SessionResult::Pending { request_id } if matches!(session.wait_for_operation(request_id), SessionResult::Success(CommandResult::NoteRenamed { .. }))
    ));
    let bytes = fs.read_if_exists(&to).unwrap().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(text.starts_with("---\naliases: \"note\"\n---\nhello"));
    let manager = session.buffer_manager.lock().unwrap();
    assert_eq!(
        manager.get_buffer_by_id(buffer_id).unwrap().text(),
        text.trim_end_matches('\n')
    );
}

#[test]
fn none_strategy_keeps_links_and_emits_counted_notice() {
    let (session, fs, _temp) = test_session();
    let source = session.identity.root.join("links.md");
    let from = session.identity.root.join("note.md");
    let to = session.identity.root.join("renamed.md");
    fs.write_new(&source, b"See [[note]]").unwrap();
    let reconcile = session
        .actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap();
    reconcile.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        session.execute(SessionCommand::RenameNote {
            from,
            to,
            strategy: Some(RenameStrategy::None),
        }),
        SessionResult::Pending { request_id } if matches!(session.wait_for_operation(request_id), SessionResult::Success(CommandResult::NoteRenamed { .. }))
    ));
    assert_eq!(
        fs.read_if_exists(&source).unwrap().unwrap(),
        b"See [[note]]"
    );
    assert!(matches!(
        session.notice.try_recv(),
        Ok(crate::channels::Notice::LinksBroken { count: 1, .. })
    ));
}

#[test]
fn skipped_rename_patch_increments_persisted_counter() {
    let (session, fs, temp) = test_session();
    let source = session.identity.root.join("links.md");
    fs.write_new(&source, b"See [[note]]").unwrap();
    session
        .actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let (buffer_id, revision) = match open_to_terminal(&session, source.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        result => panic!("expected inbound note to open: {result:?}"),
    };
    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision,
            ops: vec![flavite_buffer::undo::EditOp::new(
                Span::new(TextByte(0), TextByte("See [[note]]".len())),
                "No link".into(),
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
        SessionResult::Success(CommandResult::EditsApplied { .. })
    ));
    let rename = session.execute(SessionCommand::RenameNote {
        from: session.identity.root.join("note.md"),
        to: session.identity.root.join("renamed.md"),
        strategy: Some(RenameStrategy::Rewrite),
    });
    let result = match rename {
        SessionResult::Pending { request_id } => session.wait_for_operation(request_id),
        result => result,
    };
    assert!(matches!(result, SessionResult::Error { .. }));
    assert_eq!(session.rename_items_skipped_total(), 1);
    let conn = flavite_index::open_or_init(&temp.path().join("index.sqlite3")).unwrap();
    let persisted: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key='rename.items_skipped_total'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(persisted, "1");
}

#[test]
fn attachment_rename_rewrites_open_embed_buffer_through_journal() {
    let (session, fs, _temp) = test_session();
    let old = session.identity.root.join("image.png");
    let new = session.identity.root.join("renamed-image.png");
    let source = session.identity.root.join("embeds.md");
    fs.write_new(&old, b"image bytes").unwrap();
    fs.write_new(&source, b"![[image.png]] and ![[other.png]]")
        .unwrap();
    let reconcile = session
        .actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap();
    reconcile.recv_timeout(Duration::from_secs(2)).unwrap();
    let (buffer_id, _) = match open_to_terminal(&session, source.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected embedding note to open: {other:?}"),
    };
    let result = session.execute(SessionCommand::RenameNote {
        from: old.clone(),
        to: new.clone(),
        strategy: Some(RenameStrategy::Rewrite),
    });
    assert!(
        matches!(result, SessionResult::Pending { request_id } if matches!(session.wait_for_operation(request_id), SessionResult::Success(CommandResult::NoteRenamed { .. })))
    );
    assert!(!fs.exists(&old).unwrap());
    assert!(fs.exists(&new).unwrap());
    assert_eq!(
        session
            .buffer_manager
            .lock()
            .unwrap()
            .get_buffer_by_id(buffer_id)
            .unwrap()
            .text(),
        "![[renamed-image.png]] and ![[other.png]]"
    );
    assert_eq!(
        fs.read_if_exists(&source).unwrap().unwrap(),
        b"![[renamed-image.png]] and ![[other.png]]"
    );
}

#[test]
fn renamed_open_note_autosaves_after_idle_tick() {
    let (mut session, fs, _temp) = test_session();
    let from = session.identity.root.join("note.md");
    let to = session.identity.root.join("autosaved.md");
    session.autosave_idle_interval = Duration::from_millis(5);
    let (buffer_id, revision) = match open_to_terminal(&session, from.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected open, got {other:?}"),
    };
    edit_append(&session, buffer_id, revision, "!");
    assert!(matches!(
        rename_to_terminal(&session, from, to.clone()),
        SessionResult::Success(CommandResult::NoteRenamed { .. })
    ));

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        session.pump();
        if fs.read_if_exists(&to).unwrap().as_deref() == Some(&b"hello!"[..]) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("renamed open note was not autosaved under its new path");
}

#[test]
fn t2_reconcile_rekeys_open_buffer_and_emits_suggestion() {
    let fs = MemFs::new();
    let root = PathBuf::from(format!("/test/vault-rekey-{}", uuid::Uuid::new_v4()));
    fs.create_dir_all(&root).unwrap();
    let old_path = root.join("old-name.md");
    let new_path = root.join("new-name.md");
    fs.write_new(&old_path, b"---\nid: Stable-Note\n---\n# Original\n")
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("index.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), root.clone(), vec![1, 2, 3]);
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs.clone()) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .build()
        .unwrap()
        .start()
        .unwrap();
    actor.get_version().unwrap();
    let channels = ChannelSet::new();
    let session = Session::new(
        identity,
        actor.clone(),
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    let buffer_id = match open_to_terminal(&session, old_path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected open, got {other:?}"),
    };

    fs.remove(&old_path).unwrap();
    fs.write_new(&new_path, b"---\nid: stable-note\n---\n# Original\n")
        .unwrap();
    let response = actor
        .submit_reconcile(ReconcileScope::Full, ReconcileMode::VerifyContent)
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(matches!(
        response,
        crate::actor::VaultActorResp::ReconcileComplete { .. }
    ));
    session.pump();

    assert_eq!(session.get_buffer_id(&new_path), Some(buffer_id));
    assert_eq!(session.get_buffer_id(&old_path), None);
    assert!(session.drain_notices().iter().any(|notice| matches!(
        notice,
        crate::channels::Notice::RenameSuggested {
            from,
            to,
            tier: crate::channels::RenameTier::T2,
            ..
        } if from == &old_path && to == &new_path
    )));
    let _ = actor.send(crate::actor::VaultActorMsg::Shutdown);
}

#[test]
fn autosave_failure_is_counted() {
    let (mut session, fs, _temp) = test_session();
    session.autosave_idle_interval = Duration::ZERO;
    let path = session.identity.root.join("note.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected open, got {other:?}"),
    };
    edit_append(&session, buffer_id, revision, "!");
    let external = session.identity.root.join(".external-save.md");
    fs.write_new(&external, b"external bytes").unwrap();
    fs.rename_replace(&external, &path).unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && session.autosave_failures_total() == 0 {
        session.pump();
        std::thread::sleep(Duration::from_millis(2));
    }
    // M2 paydown (bounded, S6): include the Session backlog on stall.
    assert_eq!(
        session.autosave_failures_total(),
        1,
        "autosave failure never surfaced; events={:?} notices={:?}",
        session.drain_events(),
        session.drain_notices()
    );
}

#[test]
fn rename_onto_open_destination_is_refused_preflight() {
    let (session, _fs, _temp) = test_session();
    let from = session.identity.root.join("note.md");
    let to = session.identity.root.join("destination.md");
    assert!(matches!(
        open_to_terminal(&session, to.clone()),
        SessionResult::Success(CommandResult::NoteOpened { .. })
    ));

    let result = session.execute(SessionCommand::RenameNote {
        from,
        to,
        strategy: Some(RenameStrategy::Rewrite),
    });

    assert!(
        matches!(result, SessionResult::Error { message } if message.starts_with("destination-open:"))
    );
}

#[test]
fn session_rejects_invalid_lifecycle_operations_and_reports_unavailable_recovery() {
    let (mut session, _fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let missing = session.identity.root.join("missing.md");
    let never_opened = session.identity.root.join("never-opened.md");

    assert!(matches!(
        open_to_terminal(&session, missing.clone()),
        SessionResult::Success(CommandResult::NoteOpened { .. })
    ));
    assert!(matches!(
        session.execute(SessionCommand::CloseNote {
            path: never_opened.clone(),
            retain_recovery: false,
        }),
        SessionResult::Error { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::SaveNote { path: never_opened }),
        SessionResult::Error { .. }
    ));

    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("unexpected open result: {other:?}"),
    };
    assert!(matches!(
        open_to_terminal(&session, path.clone()),
        SessionResult::Success(CommandResult::NoteOpened { buffer_id: existing, .. }) if existing == buffer_id
    ));

    let bad_edit = session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops: vec![EditOp::new(
            Span::new(TextByte(99), TextByte(99)),
            "x".into(),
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
    assert!(matches!(bad_edit, SessionResult::Error { .. }));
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

    let changed = session.execute(SessionCommand::ApplyEdits {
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
                None,
            )
            .expect("fixture activation"),
        unit: None,
    });
    let dirty_revision = match changed {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        other => panic!("unexpected edit result: {other:?}"),
    };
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
    assert!(matches!(
        session.execute(SessionCommand::ApplyEdits {
            buffer_id,
            revision,
            ops: vec![],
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
        SessionResult::StaleRevision { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::ResolveConflict {
            path: path.clone(),
            resolution: ConflictResolution::SaveAs {
                new_path: PathBuf::from("copy.md")
            }
        }),
        SessionResult::ActionRequired {
            code: "save-as-confirm",
            ..
        }
    ));
    assert!(matches!(
        session.execute(SessionCommand::RestoreRecovery { path: path.clone() }),
        SessionResult::Error { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::DiscardRecovery { path }),
        SessionResult::Error { .. }
    ));
    session.recovery_stop.store(true, Ordering::Release);
    if let Some(worker) = session.recovery_worker.take() {
        worker.join().unwrap();
    }
    session.recovery_writer = None;
    assert!(session.recovery_tick().is_empty());
    assert!(session.flush_recovery().is_err());
    assert!(matches!(
        session.wait_for_operation(u64::MAX),
        SessionResult::Error { .. }
    ));
    assert!(dirty_revision > revision);
}
