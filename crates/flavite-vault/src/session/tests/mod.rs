use super::*;
use crate::actor::VaultActorBuilder;
use crate::channels::ChannelSet;
use crate::coalesce::WatcherEvent;
use flavite_buffer::state::BufferState;
use flavite_fs::{Fs, MemFs};
use flavite_index::IndexActor;
use flavite_syntax::text::{Span, TextByte};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn test_session() -> (Session, MemFs, tempfile::TempDir) {
    let fs = MemFs::new();
    // Private recovery backing uses the real OS filesystem; a unique root
    // keeps concurrent tests and CI phases from sharing recovery journals.
    let root = PathBuf::from(format!("/test/vault-{}", uuid::Uuid::new_v4()));
    fs.create_dir_all(&root).unwrap();
    fs.write_new(&root.join("note.md"), b"hello").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("index.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), root, vec![1, 2, 3]);
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs.clone()) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .build()
        .unwrap()
        .start()
        .unwrap();
    let channels = ChannelSet::new();
    let session = Session::new(
        identity,
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    (session, fs, temp)
}

/// Open through the async flight and wait, for tests that need the
/// buffer identity immediately.
fn open_to_terminal(session: &Session, path: PathBuf) -> SessionResult {
    match session.execute(SessionCommand::OpenNote {
        path,
        policy: OpenPolicy::CreateIfMissing,
    }) {
        SessionResult::Pending { request_id } => session.wait_for_operation(request_id),
        result => result,
    }
}

fn save_to_terminal(session: &Session, path: PathBuf) -> SessionResult {
    match session.execute(SessionCommand::SaveNote { path }) {
        SessionResult::Pending { request_id } => session.wait_for_operation(request_id),
        result => result,
    }
}

#[test]
fn test_session_builder() {
    let identity = VaultIdentity::new(
        uuid::Uuid::now_v7(),
        PathBuf::from(format!("/test/vault-builder-{}", uuid::Uuid::new_v4())),
        vec![1, 2, 3, 4],
    );
    let fs = MemFs::new();
    fs.create_dir_all(&identity.root).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("builder.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .build()
        .unwrap()
        .start()
        .unwrap();
    let channels = ChannelSet::new();
    let session = SessionBuilder::new()
        .with_identity(identity)
        .with_actor(actor)
        .with_buffer_manager(BufferManager::new())
        .with_pulse(channels.pulse)
        .with_notice(channels.notice)
        .with_config(VaultConfig::default())
        .build()
        .unwrap();
    assert!(
        session
            .buffer_manager()
            .lock()
            .unwrap()
            .all_buffers()
            .is_empty()
    );
}

#[test]
fn open_recovery_notices_are_emitted_once_and_ackable() {
    let (session, _fs, _temp) = test_session();
    *session.recovery_notices.lock().unwrap() =
        vec!["rename-diverged", "journal-quarantined"].into();
    session.pump();
    let first = session.notice.try_recv().unwrap();
    let second = session.notice.try_recv().unwrap();
    assert!(matches!(
        first,
        crate::channels::Notice::ActionRequired {
            code: "rename-diverged",
            ..
        }
    ));
    assert!(matches!(
        second,
        crate::channels::Notice::ActionRequired {
            code: "journal-quarantined",
            ..
        }
    ));
    session.notice.ack(&first);
    session.notice.ack(&second);
    session.pump();
    assert!(session.notice.try_recv().is_err());
}

#[test]
fn test_request_counter() {
    let (session, _, _) = test_session();
    assert_eq!(session.next_request_id(), 0);
    assert_eq!(session.next_request_id(), 1);
}

/// S4/FR-7 core contract, proven on the shared containment core that
/// both turn wrappers call: log + `panics_total` + `SessionEvent::Panicked`
/// + honest error result naming the panic. Removing any leg fails it.
#[test]
fn contained_panic_records_event_counter_and_error() {
    let (session, _fs, _temp) = test_session();

    let result =
        session.record_contained_panic(&String::from("disk write tripped an assert"), "execute");
    match result {
        SessionResult::Error { message } => {
            assert!(
                message.contains("session turn panicked during execute"),
                "error must name the turn honestly: {message}"
            );
            assert!(message.contains("disk write tripped an assert"));
        }
        other => panic!("expected contained-panic error, got {other:?}"),
    }
    assert_eq!(session.panics_total.load(Ordering::SeqCst), 1);

    let events = session.drain_events();
    let panicked: Vec<&SessionEvent> = events
        .iter()
        .filter(|e| matches!(e, SessionEvent::Panicked { .. }))
        .collect();
    assert_eq!(panicked.len(), 1, "contained panic emits exactly one event");
    assert!(matches!(
        panicked[0],
        SessionEvent::Panicked { message, panics_total: 1 }
            if message == "disk write tripped an assert"
    ));

    // A second containment accumulates: the event carries the running
    // total so hosts can alert on `panics_total > 0` (R1 signal).
    session.record_contained_panic(&"again", "pump");
    assert_eq!(session.panics_total.load(Ordering::SeqCst), 2);
    let second = session
        .drain_events()
        .into_iter()
        .find(|e| matches!(e, SessionEvent::Panicked { .. }));
    assert!(matches!(
        second,
        Some(SessionEvent::Panicked {
            panics_total: 2,
            ..
        })
    ));
}

/// Payload downcast chain locked by Q3: `&str` → `String` → debug
/// backstop.
#[test]
fn panic_message_downcasts_through_the_chain() {
    assert_eq!(panic_message(&"static slice"), "static slice");
    assert_eq!(panic_message(&String::from("owned string")), "owned string");
    // Non-string payloads fall back to the Debug representation;
    // `dyn Any`'s Debug is opaque ("Any { .. }") — the message is still
    // honest about being a panic without claiming payload detail.
    assert_eq!(panic_message(&42u8), "Any { .. }");
}

/// Wrapper transparency: no happy-path result is swallowed by the
/// containment. `execute` returns exactly what the turn returns and
/// `pump` completes; `panics_total` stays 0 across real traffic.
#[test]
fn execute_and_pump_wrappers_pass_results_through() {
    let (session, _fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");

    let result = session.execute(SessionCommand::SaveNote { path: path.clone() });
    assert!(
        !matches!(&result, SessionResult::Error { message }
                if message.contains("session turn panicked")),
        "happy path must not be reported as a contained panic: {result:?}"
    );
    session.pump();
    let again = session.execute(SessionCommand::SaveNote { path });
    assert!(!matches!(&again, SessionResult::Error { message }
                if message.contains("session turn panicked")),);
    assert_eq!(session.panics_total.load(Ordering::SeqCst), 0);
}

/// NFR-2 at the turn level: one panic-while-held poisons a Session
/// mutex, and afterwards `execute`, `pump`, and `drain_events` must
/// complete (with recovery counted), not cascade into a wedged vault.
/// This test can fail: revert any S3 site and later turns panic.
#[test]
fn poisoned_mutex_does_not_wedge_execute_pump_or_drain() {
    let _serial = crate::sync::poison_test_serial()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (session, _fs, _temp) = test_session();

    crate::sync::poison_mutex_for_test(&session.save_flights);
    let before = crate::sync::POISON_RECOVERIES.load(Ordering::Relaxed);

    // Every later turn touches the poisoned mutex through recovering
    // locks; none of this may panic.
    let path = session.identity.root.join("note.md");
    let _ = session.execute(SessionCommand::SaveNote { path });
    session.pump();
    let _ = session.drain_events();

    let live = crate::sync::POISON_RECOVERIES.load(Ordering::Relaxed);
    assert!(live > before, "recoveries must be counted, not hidden");
    assert_eq!(
        session.poison_recoveries_total.load(Ordering::Relaxed),
        live,
        "drain_events must mirror the process counter into the Session"
    );
    assert_eq!(session.panics_total.load(Ordering::SeqCst), 0);
}

/// Keep-alive in-flight save so `operation_in_flight` answers `true`
/// without a live worker: the sender stays with the caller, the
/// receiver parks in the flight table until the test delivers.
fn fabricate_inflight_save(
    session: &Session,
    request_id: u64,
) -> crossbeam::channel::Sender<crate::actor::VaultActorResp> {
    let (keep_tx, keep_rx) = crossbeam::channel::unbounded();
    session.save_flights.lock_recovering().insert(
        request_id,
        SaveFlight {
            request: SaveRequest {
                request_id,
                path: session.identity.root.join("note.md"),
                note_key: b"fabricated-key".to_vec(),
                bytes: Vec::new(),
                merge_base: Vec::new(),
                precondition: crate::save::DiskPrecondition::Existing([7u8; 32]),
                buffer_id: request_id,
                revision: 0,
            },
            response: keep_rx,
            queued: None,
        },
    );
    keep_tx
}

/// S6/Q4: a headless wait must NOT hold the driving turn. Thread A
/// waits an in-flight save while thread B executes unrelated commands
/// for a fixed window. Under the former turn-holding wait B is starved
/// for the entire window (it blocks on the first `execute`), which is
/// exactly what this test shows red against the old design.
#[test]
fn wait_for_operation_returns_without_turn_and_terminates() {
    let (session, _fs, _temp) = test_session();
    let request_id = 7_777u64;
    let _keep = fabricate_inflight_save(&session, request_id);
    let session = std::sync::Arc::new(session);

    std::thread::scope(|scope| {
        let waiter = {
            let session = std::sync::Arc::clone(&session);
            scope.spawn(move || session.wait_for_operation(request_id))
        };
        let driver = {
            let session = std::sync::Arc::clone(&session);
            scope.spawn(move || {
                let started = std::time::Instant::now();
                let mut completed = 0u64;
                while started.elapsed() < Duration::from_millis(250) {
                    // Cheap unrelated command: closing a never-opened
                    // path is a preflight error and mutates nothing.
                    session.execute(SessionCommand::CloseNote {
                        path: session.identity.root.join("not-open.md"),
                        retain_recovery: false,
                    });
                    completed += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
                completed
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        // Deliver through the production writer. This test's subject is
        // the turn, not the wake latency (the wake-edge test pins that).
        session.record_completion(
            request_id,
            SessionResult::Error {
                message: "test-delivered".into(),
            },
        );
        let b_count = driver.join().expect("driver thread");
        let result = waiter.join().expect("waiter thread");
        assert!(
            matches!(&result, SessionResult::Error { message } if message == "test-delivered"),
            "{result:?}"
        );
        assert!(
            b_count >= 20,
            "waiter starved the driving turn: B completed only {b_count} commands in 250ms"
        );
    });
}

/// S6 wake-edge proof: a completion recorded on another thread wakes a
/// parked waiter materially BEFORE its 25 ms tick ceiling. If
/// `record_completion`'s `notify_all` regressed to a silent push, the
/// wake would wait out the remaining tick — near-certainly > 5 ms.
#[test]
fn wait_wakes_on_completion_from_another_thread() {
    let (session, _fs, _temp) = test_session();
    let request_id = 8_888u64;
    let _keep = fabricate_inflight_save(&session, request_id);
    let session = std::sync::Arc::new(session);

    std::thread::scope(|scope| {
        let waiter = {
            let session = std::sync::Arc::clone(&session);
            scope.spawn(move || session.wait_for_operation(request_id))
        };
        // Guarantee the waiter is parked before delivery is timed.
        std::thread::sleep(Duration::from_millis(30));
        let started = std::time::Instant::now();
        session.record_completion(
            request_id,
            SessionResult::Success(CommandResult::NoteClosed),
        );
        let result = waiter.join().expect("waiter thread");
        let woke_in = started.elapsed();
        assert!(matches!(
            result,
            SessionResult::Success(CommandResult::NoteClosed)
        ));
        assert!(
            woke_in < Duration::from_millis(5),
            "wake came on the tick, not the notify edge: {woke_in:?} (WAIT_TICK is {WAIT_TICK:?})"
        );
    });
}

/// R4/NFR-3: forward progress is bounded without any notify —
/// (a) an unknown request id returns the honest
/// "unknown or already-drained" error immediately, never parking;
/// (b) an in-flight id that never completes parks at the tick ceiling:
/// over a 600 ms window the observed waiter takes ~24 parks (bound
/// 40/s), proving neither a 1 ms spin nor a hang; a delivery still
/// terminates it afterwards.
///
/// The park counter observes only a designated request id (and the test
/// serializes that designation) so concurrent waiters in other tests
/// cannot contaminate the budget.
#[test]
fn unknown_and_parked_waits_make_bounded_progress() {
    let _serial = crate::sync::poison_test_serial()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (session, _fs, _temp) = test_session();

    // (a) Unknown id: immediate, no park.
    let before_parks = crate::sync::WAIT_PARKS.load(Ordering::Relaxed);
    let unknown = session.wait_for_operation(9_999);
    assert!(
        matches!(&unknown, SessionResult::Error { message }
                if message == "unknown or already-drained operation 9999"),
        "{unknown:?}"
    );
    assert_eq!(
        crate::sync::WAIT_PARKS.load(Ordering::Relaxed),
        before_parks,
        "the unknown-id exit must not park"
    );

    // (b) Never-completed in-flight id: tick-bounded parks, then a
    // delivery ends the wait.
    let request_id = 6_666u64;
    let _keep = fabricate_inflight_save(&session, request_id);
    crate::sync::OBSERVED_WAIT_ID.store(request_id, Ordering::Relaxed);
    crate::sync::WAIT_PARKS.store(0, Ordering::Relaxed);
    let session = std::sync::Arc::new(session);
    std::thread::scope(|scope| {
        let waiter = {
            let session = std::sync::Arc::clone(&session);
            scope.spawn(move || session.wait_for_operation(request_id))
        };
        std::thread::sleep(Duration::from_millis(600));
        assert!(
            !waiter.is_finished(),
            "a never-completed wait must stay parked, not exit silently"
        );
        let parks = crate::sync::WAIT_PARKS.load(Ordering::Relaxed);
        session.record_completion(request_id, SessionResult::Busy);
        let result = waiter.join().expect("waiter thread");
        crate::sync::OBSERVED_WAIT_ID.store(u64::MAX, Ordering::Relaxed);
        assert!(matches!(result, SessionResult::Busy));
        // ≤ 40/s budget over 600 ms = 24, plus scheduling slack; a 1 ms
        // spin would show ~600 parks. ≥ 10 proves timeout-driven
        // forward progress rather than a lost-wakeup hang.
        assert!(
            (10..=40).contains(&parks),
            "idle waiter parked {parks} times in ~600ms — expected ~24 (25ms tick), \
                 the old 1ms poll would show ~600"
        );
    });
}

/// FR-10 unit leg: a recorded completion is visible to `take_completion`
/// and `drain_operation_completions` with FIFO order; taking one id is
/// lossless for the others (the ledger contract of the old inline scan).
#[test]
fn recorded_completions_are_lossless_and_fifo() {
    let (session, _fs, _temp) = test_session();
    session.record_completion(1, SessionResult::Busy);
    session.record_completion(
        2,
        SessionResult::Error {
            message: "second".into(),
        },
    );
    session.record_completion(3, SessionResult::Success(CommandResult::NoteClosed));

    let taken = session.take_completion(2);
    match &taken {
        Some(SessionResult::Error { message }) => assert_eq!(message, "second"),
        other => panic!("expected the recorded error for id 2, got {other:?}"),
    }
    assert!(session.take_completion(2).is_none(), "take is consuming");

    let drained = session.drain_operation_completions();
    assert_eq!(
        drained
            .iter()
            .map(|completion| completion.request_id)
            .collect::<Vec<_>>(),
        vec![1, 3],
        "untouched completions keep FIFO order after a mid-queue take"
    );
}

#[test]
fn recorded_edits_and_history_restores_rearm_the_existing_autosave_lifecycle() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        result => panic!("open failed: {result:?}"),
    };
    let target = match session.execute(SessionCommand::EditingHistory {
        buffer_id,
        revision,
        cursor: None,
        limit: 1,
    }) {
        SessionResult::Success(CommandResult::EditingHistory { page, .. }) => {
            page.entries[0].target
        }
        result => panic!("history failed: {result:?}"),
    };
    session
        .autosave_attempted
        .lock()
        .unwrap()
        .insert(path.clone(), revision);
    let changed = match session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops: vec![EditOp::new(Span::new(TextByte(0), TextByte(0)), "A".into())],
        undo_policy: flavite_buffer::undo::UndoPolicy::Context { origin: 1 },
        editor: Some(flavite_buffer::history::EditorEdit {
            before_primary: 0,
            origin: format!("{:032x}", 1),
            kind: flavite_buffer::history::EditKind::Typing,
            before: vec![[0, 0, 0]],
            after: vec![[0, 1, 1]],
            primary: 0,
        }),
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
    }) {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        result => panic!("edit failed: {result:?}"),
    };
    assert!(session.last_edit.lock().unwrap().contains_key(&path));
    assert!(
        !session
            .autosave_attempted
            .lock()
            .unwrap()
            .contains_key(&path)
    );
    session.last_edit.lock().unwrap().remove(&path);
    session
        .autosave_attempted
        .lock()
        .unwrap()
        .insert(path.clone(), changed);
    assert!(matches!(
        session.execute(SessionCommand::RestoreEditingState {
            buffer_id,
            revision: changed,
            target,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(changed),
                    None
                )
                .expect("fixture activation"),
        }),
        SessionResult::Success(CommandResult::EditingStateRestored { .. })
    ));
    assert!(session.last_edit.lock().unwrap().contains_key(&path));
    assert!(
        !session
            .autosave_attempted
            .lock()
            .unwrap()
            .contains_key(&path)
    );
    assert_eq!(
        fs.read_if_exists(&path).unwrap().unwrap(),
        b"hello",
        "history movement itself never writes disk"
    );
}

#[test]
fn reconcile_and_save_completions_keep_request_identity_and_revision() {
    let (session, fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected opened note, got {other:?}"),
    };
    let first_revision = match session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops: vec![EditOp::new(
            Span::new(TextByte(5), TextByte(5)),
            " one".into(),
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
    }) {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        other => panic!("expected first edit, got {other:?}"),
    };

    let first_save = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("expected first save to be admitted, got {other:?}"),
    };
    let second_revision = match session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision: first_revision,
        ops: vec![EditOp::new(
            Span::new(TextByte(9), TextByte(9)),
            " two".into(),
        )],
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: session
            .issue_editor_operation(
                buffer_id,
                session
                    .shared_buffer_snapshot(buffer_id, None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(first_revision),
                None,
            )
            .expect("fixture activation"),
        unit: None,
    }) {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        other => panic!("expected second edit, got {other:?}"),
    };
    let superseded = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("expected queued save to be admitted, got {other:?}"),
    };
    let final_revision = match session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision: second_revision,
        ops: vec![EditOp::new(
            Span::new(TextByte(13), TextByte(13)),
            " three".into(),
        )],
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: session
            .issue_editor_operation(
                buffer_id,
                session
                    .shared_buffer_snapshot(buffer_id, None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(second_revision),
                None,
            )
            .expect("fixture activation"),
        unit: None,
    }) {
        SessionResult::Success(CommandResult::EditsApplied { new_revision, .. }) => new_revision,
        other => panic!("expected third edit, got {other:?}"),
    };
    let final_save = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("expected coalesced save to be admitted, got {other:?}"),
    };

    assert!(matches!(
        session.wait_for_operation(first_save),
        SessionResult::Success(CommandResult::NoteSaved { .. })
    ));
    assert!(matches!(
        session.wait_for_operation(superseded),
        SessionResult::Superseded {
            request_id,
            by_request
        } if request_id == superseded && by_request == final_save
    ));
    assert!(matches!(
        session.wait_for_operation(final_save),
        SessionResult::Success(CommandResult::NoteSaved { saved_revision, .. })
            if saved_revision == final_revision
    ));
    assert_eq!(
        fs.read_if_exists(&path).unwrap().unwrap(),
        b"hello one two three"
    );

    let reconcile = match session.execute(SessionCommand::Reconcile {
        scope: ReconcileScope::Full,
        mode: ReconcileMode::VerifyContent,
    }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("expected reconcile to be admitted, got {other:?}"),
    };
    assert!(matches!(
        session.wait_for_operation(reconcile),
        SessionResult::Success(CommandResult::ReconcileComplete { .. })
    ));
    assert!(session.drain_operation_completions().is_empty());
    assert!(matches!(
        session.wait_for_operation(reconcile),
        SessionResult::Error { .. }
    ));
}

#[test]
fn session_open_edit_undo_redo_and_close_tracks_buffer_state() {
    let (session, _fs, _temp) = test_session();
    let path = session.identity.root.join("note.md");
    let opened = open_to_terminal(&session, path.clone());
    let (buffer_id, revision) = match opened {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected opened note, got {other:?}"),
    };
    assert!(session.is_open(&path));
    assert_eq!(session.get_buffer_id(&path), Some(buffer_id));
    let shared = session.shared_buffer_snapshot(buffer_id, None).unwrap();
    assert_eq!(shared.text.materialize().as_ref(), "hello");
    assert!(
        session
            .shared_snapshots
            .lock()
            .unwrap()
            .contains_key(&buffer_id)
    );
    assert!(matches!(
        open_to_terminal(&session, path.clone()),
        SessionResult::Success(CommandResult::NoteOpened { .. })
    ));

    let edit = EditOp::new(Span::new(TextByte(5), TextByte(5)), " world".into());
    let edited = session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision,
        ops: vec![edit],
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
    assert!(matches!(
        edited,
        SessionResult::Success(CommandResult::EditsApplied { .. })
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
    let edited_revision = session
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
        SessionResult::StaleRevision { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::Undo {
            buffer_id,
            revision: edited_revision,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(edited_revision),
                    None
                )
                .expect("fixture activation"),
        }),
        SessionResult::Success(CommandResult::UndoPerformed { .. })
    ));
    let undone_revision = session
        .buffer_manager()
        .lock()
        .unwrap()
        .get_buffer_by_id(buffer_id)
        .unwrap()
        .revision();
    assert!(matches!(
        session.execute(SessionCommand::Redo {
            buffer_id,
            revision: edited_revision,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(edited_revision),
                    None
                )
                .expect("fixture activation"),
        }),
        SessionResult::StaleRevision { .. }
    ));
    assert!(matches!(
        session.execute(SessionCommand::Redo {
            buffer_id,
            revision: undone_revision,
            operation: session
                .issue_editor_operation(
                    buffer_id,
                    session
                        .shared_buffer_snapshot(buffer_id, None)
                        .map(|snapshot| snapshot.revision)
                        .unwrap_or(undone_revision),
                    None
                )
                .expect("fixture activation"),
        }),
        SessionResult::Success(CommandResult::RedoPerformed { .. })
    ));
    let request_id = match session.execute(SessionCommand::SaveNote { path: path.clone() }) {
        SessionResult::Pending { request_id } => request_id,
        other => panic!("save must be admitted asynchronously: {other:?}"),
    };
    assert!(matches!(
        session.wait_for_operation(request_id),
        SessionResult::Success(CommandResult::NoteSaved { .. })
    ));
    assert_eq!(_fs.read_if_exists(&path).unwrap().unwrap(), b"hello world");
    assert!(matches!(
        session.execute(SessionCommand::CloseNote {
            path: path.clone(),
            retain_recovery: false,
        }),
        SessionResult::Success(CommandResult::NoteClosed)
    ));
    assert!(!session.is_open(&path));
    assert!(
        !session
            .shared_snapshots
            .lock()
            .unwrap()
            .contains_key(&buffer_id)
    );
    assert!(matches!(
        session.execute(SessionCommand::CloseNote {
            path,
            retain_recovery: false,
        }),
        SessionResult::Error { .. }
    ));
}

#[test]
fn watcher_change_conflicts_with_dirty_buffer_through_session_pump() {
    let fs = MemFs::new();
    let root = PathBuf::from("/watch/vault");
    fs.create_dir_all(&root).unwrap();
    let path = root.join("note.md");
    fs.write_new(&path, b"hello").unwrap();
    let clean_path = root.join("clean.md");
    fs.write_new(&clean_path, b"clean before").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("session-watch.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), root.clone(), vec![1, 2, 3]);
    let (event_tx, event_rx) = crate::actor::event_source_channel();
    let channels = ChannelSet::new();
    let pulse_rx = channels.pulse.receiver();
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs.clone()))
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .with_event_source(event_rx)
        .with_pulse_sender(channels.pulse.sender())
        .build()
        .unwrap()
        .start()
        .unwrap();
    let mut session = Session::new(
        identity,
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    session.autosave_idle_interval = Duration::from_secs(60);
    let (buffer_id, revision) = match open_to_terminal(&session, path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened {
            buffer_id,
            revision,
        }) => (buffer_id, revision),
        other => panic!("expected open, got {other:?}"),
    };
    let _ = session.drain_pulses();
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
        SessionResult::Success(CommandResult::EditsApplied { .. })
    ));
    let clean_id = match open_to_terminal(&session, clean_path.clone()) {
        SessionResult::Success(CommandResult::NoteOpened { buffer_id, .. }) => buffer_id,
        other => panic!("expected clean note open, got {other:?}"),
    };
    fs.write_new(&root.join(".external"), b"theirs").unwrap();
    fs.rename_replace(&root.join(".external"), &path).unwrap();
    // Bulk event pressure must still produce the conflict notice through
    // the lossless Session event path.
    for _ in 0..500 {
        event_tx.send(WatcherEvent::Modified(path.clone())).unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut conflicted = false;
    while std::time::Instant::now() < deadline {
        while pulse_rx.try_recv().is_ok() {}
        session.pump();
        conflicted = session
            .buffer_manager
            .lock()
            .unwrap()
            .get_buffer(&path)
            .unwrap()
            .state()
            == BufferState::Conflicted;
        if conflicted {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        conflicted,
        "watcher change did not conflict the dirty buffer"
    );
    assert!(session.drain_notices().iter().any(
        |notice| matches!(notice, crate::channels::Notice::Conflict { note } if note.path == path)
    ));
    fs.write_new(&root.join(".external-clean"), b"clean after")
        .unwrap();
    fs.rename_replace(&root.join(".external-clean"), &clean_path)
        .unwrap();
    event_tx
        .send(WatcherEvent::Modified(clean_path.clone()))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        session.pump();
        if session
            .buffer_manager
            .lock()
            .unwrap()
            .get_buffer_by_id(clean_id)
            .unwrap()
            .text()
            == "clean after"
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let manager = session.buffer_manager.lock().unwrap();
    let clean = manager.get_buffer_by_id(clean_id).unwrap();
    assert_eq!(clean.state(), BufferState::Clean);
    assert_eq!(clean.text(), "clean after");
}

mod part2;
mod part3;
