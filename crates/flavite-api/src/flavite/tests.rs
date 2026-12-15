use super::*;

/// FR-8 passthrough: a vault `SessionEvent::Panicked` must convert onto
/// the api event surface so hosts see it without importing vault types.
/// Removing the `Panicked` arm in `session_event_to_api` fails this.
#[test]
fn session_panicked_event_surfaces_on_api_tier() {
    use flavite_vault::session::SessionEvent;
    let vault = ApiVaultRef::new(uuid::Uuid::new_v4(), PathBuf::from("/test/vault"));

    let mapped = Flavite::session_event_to_api(
        &vault,
        SessionEvent::Panicked {
            message: "disk write tripped an assert".into(),
            panics_total: 3,
        },
    );
    assert!(
        matches!(
            mapped,
            Some(crate::Event::SessionPanicked {
                ref message,
                panics_total: 3,
                ..
            }) if message == "disk write tripped an assert"
        ),
        "Panicked must surface: {mapped:?}"
    );
    assert_eq!(
        mapped.unwrap().event_type(),
        "session_panicked",
        "event_type must name the new variant"
    );

    // Existing externally observable behavior preserved (FR-13): the
    // change-detected mapping is untouched, other variants stay on
    // their dedicated channels (filtered here as before).
    let external = Flavite::session_event_to_api(
        &vault,
        SessionEvent::ExternalChangeDetected {
            path: PathBuf::from("/test/vault/note.md"),
            deleted: false,
        },
    );
    assert!(matches!(
        external,
        Some(crate::Event::ExternalChangeDetected { .. })
    ));
    assert!(
        Flavite::session_event_to_api(
            &vault,
            SessionEvent::RecoveryAvailable {
                path: PathBuf::from("/test/vault/note.md"),
            },
        )
        .is_none()
    );
}

fn test_flavite() -> (Flavite, PathBuf, tempfile::TempDir) {
    use flavite_buffer::manager::BufferManager;
    use flavite_fs::{Fs, MemFs};
    use flavite_index::IndexActor;
    use flavite_vault::actor::VaultActorBuilder;
    use flavite_vault::channels::ChannelSet;

    let fs = MemFs::new();
    let root = PathBuf::from("/test/flavite-api-vault");
    fs.create_dir_all(&root).unwrap();
    fs.write_new(&root.join("note.md"), b"hello").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("index.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), root.clone(), vec![1, 2, 3]);
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .build()
        .unwrap()
        .start()
        .unwrap();
    let channels = ChannelSet::new();
    let session = Session::new(
        identity.clone(),
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    let flavite = Flavite::with_session(
        session,
        ApiVaultRef::new(identity.uuid, identity.root),
        VaultConfig::default(),
    )
    .unwrap();
    // The injected index database rides the temp dir, not the global
    // cache path; rebind the search-session snapshot source to it.
    flavite.query_service().set_search_db_path(db);
    (flavite, root, temp)
}

fn await_initial_reconcile(flavite: &Flavite) {
    let request_id = match flavite.session.execute(SessionCommand::Reconcile {
        scope: flavite_vault::ReconcileScope::Full,
        mode: flavite_vault::ReconcileMode::VerifyContent,
    }) {
        SessionResult::Pending { request_id } => request_id,
        result => panic!("reconcile was not admitted: {result:?}"),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        flavite.pump();
        if let Some(result) = flavite
            .session
            .drain_operation_completions()
            .into_iter()
            .find(|completion| completion.request_id == request_id)
        {
            assert!(matches!(result.result, SessionResult::Success(_)));
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "initial reconcile timed out; session backlog={:?} api pending={:?}",
            flavite
                .session
                .drain_operation_completions()
                .into_iter()
                .map(|completion| completion.request_id)
                .collect::<Vec<_>>(),
            flavite.pending_requests.lock_recovering().len(),
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn note_rename_is_registered_typed_and_requires_write_capability() {
    let (flavite, _root, _temp) = test_flavite();
    let spec = flavite.command_registry().get_spec("note.rename").unwrap();
    assert!(spec.requires_write);
    assert_eq!(
        spec.required_capabilities,
        vec![crate::Capability::WriteNotes {
            scope: crate::WriteScope::Vault
        }]
    );
    let valid = serde_json::json!({
        "from": "note.md",
        "to": "renamed.md",
        "strategy": "alias"
    });
    spec.args.validate(&valid).unwrap();
    assert!(
        spec.args
            .validate(&serde_json::json!({
                "from": "note.md",
                "to": "renamed.md",
                "strategy": "invalid"
            }))
            .is_err()
    );

    let result = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(71, "note.rename", valid, crate::Origin::Plugin),
    ));
    assert!(matches!(
        result,
        ExecutionResult::Rejected(crate::RejectedResult {
            reason: crate::RejectionReason::CapabilityDenied,
            ..
        })
    ));
}

#[test]
fn built_in_commands_have_only_canonical_ids() {
    let (flavite, _root, _temp) = test_flavite();
    let registry = flavite.command_registry();
    for canonical in [
        "note.open",
        "note.save",
        "buffer.undo",
        "buffer.redo",
        "vault.reconcile",
        "note.rename",
        "conflict.resolve",
    ] {
        assert!(registry.get_spec(canonical).is_some(), "{canonical}");
    }
    for retired in [
        "open_note",
        "save_note",
        "undo",
        "redo",
        "reconcile",
        "rename_note",
        "close_note",
        "resolve_conflict",
    ] {
        assert!(registry.get_spec(retired).is_none(), "{retired}");
    }
}

#[test]
fn notice_acknowledgement_ledger_is_bounded_and_ackable() {
    let (flavite, _root, _temp) = test_flavite();
    for _ in 0..(MAX_NOTICE_ACKS + 5) {
        flavite
            .session
            .notice_channel()
            .send(flavite_vault::channels::Notice::ActionRequired {
                code: "ledger-test",
                note: None,
            });
    }
    let first = flavite.poll_events(usize::MAX);
    assert_eq!(first.len(), MAX_NOTICE_ACKS);
    assert_eq!(flavite.outstanding_notice_count(), MAX_NOTICE_ACKS);
    let blocked = flavite.poll_events(usize::MAX);
    assert!(blocked.iter().all(|delivery| delivery.notice_id.is_none()));
    assert_eq!(flavite.outstanding_notice_count(), MAX_NOTICE_ACKS);
    for delivery in first {
        assert!(flavite.acknowledge_notice(delivery.notice_id.unwrap()));
    }
    let remainder = flavite.poll_events(usize::MAX);
    assert_eq!(remainder.len(), 5);
    for delivery in remainder {
        assert!(flavite.acknowledge_notice(delivery.notice_id.unwrap()));
    }
    assert_eq!(flavite.outstanding_notice_count(), 0);
}

#[test]
fn buffer_view_serialization() {
    let view = BufferView {
        buffer_id: 1,
        revision: 1,
        text: "test content".to_string(),
        base_hash: vec![1, 2, 3],
        state: flavite_buffer::state::BufferState::Clean,
        path: PathBuf::from("note.md"),
        source_format: flavite_encoding::SourceFormat::utf8(),
    };

    let json = serde_json::to_string(&view).unwrap();
    assert!(json.contains("test content"));
}

#[test]
fn revisioned_buffer_view_reads_session_owned_buffer_and_rejects_old_revision() {
    use flavite_buffer::manager::BufferManager;
    use flavite_fs::{Fs, MemFs};
    use flavite_index::IndexActor;
    use flavite_vault::actor::VaultActorBuilder;
    use flavite_vault::channels::ChannelSet;
    use flavite_vault::session::Session;
    use flavite_vault::types::VaultIdentity;

    let fs = MemFs::new();
    let root = PathBuf::from("/test/buffer-view-vault");
    fs.create_dir_all(&root).unwrap();
    fs.write_new(&root.join("note.md"), b"hello").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("index.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), root.clone(), vec![1, 2, 3]);
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .build()
        .unwrap()
        .start()
        .unwrap();
    let channels = ChannelSet::new();
    let session = Session::new(
        identity.clone(),
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    let flavite = Flavite::with_session(
        session,
        ApiVaultRef::new(identity.uuid, identity.root),
        VaultConfig::default(),
    )
    .unwrap();
    let opened = match flavite.session.execute(SessionCommand::OpenNote {
        path: root.join("note.md"),
        policy: flavite_vault::session::OpenPolicy::CreateIfMissing,
    }) {
        SessionResult::Pending { request_id } => flavite.session.wait_for_operation(request_id),
        result => result,
    };
    let buffer_id = match opened {
        SessionResult::Success(crate::session::CommandResult::NoteOpened { buffer_id, .. }) => {
            buffer_id
        }
        other => panic!("unexpected open result: {other:?}"),
    };
    let initial = flavite.get_buffer_view(buffer_id, None).unwrap();
    assert_eq!(initial.text, "hello");
    assert_eq!(initial.path, root.join("note.md"));
    assert_eq!(initial.state, flavite_buffer::state::BufferState::Clean);

    flavite.session.execute(SessionCommand::ApplyEdits {
        buffer_id,
        revision: Revision::new(initial.revision),
        ops: vec![flavite_buffer::undo::EditOp::new(
            flavite_syntax::text::Span::new(
                flavite_syntax::text::TextByte(5),
                flavite_syntax::text::TextByte(5),
            ),
            "!".into(),
        )],
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: flavite
            .session
            .issue_editor_operation(
                buffer_id,
                flavite
                    .session
                    .shared_buffer_snapshot(buffer_id, None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(Revision::new(initial.revision)),
                None,
            )
            .expect("fixture activation"),
        unit: None,
    });
    assert!(matches!(
        flavite.get_buffer_view(buffer_id, Some(Revision::new(initial.revision))),
        Err(FlaviteError::StaleBufferView { .. })
    ));
    let current = flavite.get_buffer_view(buffer_id, None).unwrap();
    assert_eq!(current.text, "hello!");
    assert_eq!(current.state, flavite_buffer::state::BufferState::Dirty);
}

#[test]
fn query_result_serialization() {
    let result = QueryResult {
        notes: vec![NoteResult {
            note_id: 1,
            path: "/test/note.md".to_string(),
            title: "Test Note".to_string(),
            excerpt: String::new(),
        }],
        epoch: 1,
        generation: 1,
        has_more: false,
    };

    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("Test Note"));
}

#[test]
fn search_session_enumerates_notes_indexed_during_vault_open() {
    let (flavite, _root, _temp) = test_flavite();
    await_initial_reconcile(&flavite);
    let page = flavite
        .search_start(
            &[crate::Capability::ReadNotes],
            crate::search_sessions::SearchQueryOptions {
                mode: crate::search_sessions::SearchMode::FullText,
                text: "hello".into(),
                page_size: 10,
            },
        )
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].path, "note.md");
    assert_eq!(page.generation, 1);
    assert!(page.next.is_none());
    assert!(!page.older_available);
    flavite
        .search_close(&[crate::Capability::ReadNotes], page.session)
        .unwrap();
}

/// §6.3/D-07: the ReadNotes requirement for the search-session surface
/// and the link commands is enforced by the registry classification —
/// a grant-less caller is refused at the dispatch entry with the
/// capability-denied reason.
#[test]
fn registry_classifies_search_and_link_commands_as_read_gated() {
    let (flavite, _root, _temp) = test_flavite();
    for id in [
        "search.start",
        "search.page",
        "search.refresh",
        "search.close",
        "note.open",
    ] {
        let spec = flavite
            .command_registry()
            .get_spec(id)
            .unwrap_or_else(|| panic!("{id} must be registered"));
        assert!(
            spec.required_capabilities
                .contains(&crate::Capability::ReadNotes),
            "{id} must require ReadNotes"
        );
    }
    let link_spec = flavite
        .command_registry()
        .get_spec("link.prepare")
        .expect("link.prepare registered");
    assert!(link_spec.requires_write);
    assert!(
        link_spec
            .required_capabilities
            .contains(&crate::Capability::ReadNotes)
    );
    assert!(
        link_spec
            .required_capabilities
            .contains(&crate::Capability::WriteNotes {
                scope: crate::WriteScope::Vault
            })
    );
}

/// §6.1 payload ceiling: an oversized command payload is refused at the
/// dispatch entry with the typed shape, before any schema decode.
#[test]
fn oversized_command_payloads_are_rejected() {
    let (flavite, root, _temp) = test_flavite();
    let oversized = serde_json::json!({
        "pad": "x".repeat(crate::command::MAX_INVOCATION_PAYLOAD_BYTES + 1),
        "path": root.join("note.md").to_string_lossy(),
    });
    let rejected = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(90, "note.save", oversized, crate::Origin::Gui),
    ));
    assert!(
        matches!(
            &rejected,
            ExecutionResult::Rejected(RejectedResult {
                reason: RejectionReason::InvalidArgs,
                ..
            })
        ),
        "oversized payload must be refused: {rejected:?}"
    );
    let message = match rejected {
        ExecutionResult::Rejected(rejected) => rejected.message,
        other => panic!("expected rejection: {other:?}"),
    };
    assert!(
        message
            .as_deref()
            .is_some_and(|message| message.contains("512")),
        "the ceiling message names the limit: {message:?}"
    );
}

#[test]
fn structural_query_endpoint_rejects_text_predicates() {
    let (flavite, _root, _temp) = test_flavite();
    await_initial_reconcile(&flavite);
    assert!(matches!(
        flavite.query_with_limit(
            &crate::Query::Text(flavite_index::query::TextLeaf::all_fields("hello")),
            10
        ),
        Err(FlaviteError::UnsupportedTextPredicate)
    ));
}

#[test]
fn query_as_enforces_read_notes_capability() {
    let (flavite, _root, _temp) = test_flavite();
    await_initial_reconcile(&flavite);
    assert!(matches!(
        flavite.query_as(
            &[],
            &crate::Query::Not(Box::new(crate::Query::Unresolved)),
            10
        ),
        Err(FlaviteError::CapabilityDenied("ReadNotes"))
    ));
    assert_eq!(
        flavite
            .query_as(
                &[crate::Capability::ReadNotes],
                &crate::Query::Not(Box::new(crate::Query::Unresolved)),
                10
            )
            .unwrap()
            .notes
            .len(),
        1
    );
}

#[test]
fn public_event_drain_maps_external_change_and_conflict() {
    use flavite_buffer::manager::BufferManager;
    use flavite_fs::{Fs, MemFs};
    use flavite_index::IndexActor;
    use flavite_vault::actor::{VaultActorBuilder, event_source_channel};
    use flavite_vault::channels::ChannelSet;
    use flavite_vault::coalesce::WatcherEvent;
    use flavite_vault::session::Session;
    use std::time::{Duration, Instant};
    let fs = MemFs::new();
    let root = PathBuf::from("/test/event-vault");
    fs.create_dir_all(&root).unwrap();
    fs.write_new(&root.join("note.md"), b"before").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("event-index.sqlite3");
    drop(flavite_index::open_or_init(&db).unwrap());
    let identity = VaultIdentity::new(uuid::Uuid::now_v7(), root.clone(), vec![7, 8, 9]);
    let (watch_tx, watch_rx) = event_source_channel();
    let actor = VaultActorBuilder::new()
        .with_fs(Box::new(fs.clone()) as Box<dyn Fs + Send + Sync>)
        .with_identity(identity.clone())
        .with_index(IndexActor::new(&db, 1).unwrap())
        .with_event_source(watch_rx)
        .build()
        .unwrap()
        .start()
        .unwrap();
    actor
        .wait_until_ready(Duration::from_secs(10))
        .expect("initial reconcile completes before external-change assertions");
    let channels = ChannelSet::new();
    let session = Session::new(
        identity.clone(),
        actor,
        BufferManager::new(),
        channels.pulse,
        channels.notice,
        VaultConfig::default(),
    );
    let flavite = Flavite::open(identity, session, VaultConfig::default()).unwrap();
    let opened = match flavite.session.execute(SessionCommand::OpenNote {
        path: PathBuf::from("note.md"),
        policy: flavite_vault::session::OpenPolicy::CreateIfMissing,
    }) {
        SessionResult::Pending { request_id } => {
            let completion = flavite.session.wait_for_operation(request_id);
            match completion {
                SessionResult::Success(crate::session::CommandResult::NoteOpened {
                    buffer_id,
                    ..
                }) => serde_json::json!({ "buffer_id": buffer_id.as_u64() }),
                other => panic!("unexpected open completion: {other:?}"),
            }
        }
        SessionResult::Success(_) => {
            unreachable!("direct Session opens are async")
        }
        other => panic!("unexpected open result: {other:?}"),
    };
    let buffer_id = opened["buffer_id"].as_u64().expect("buffer id");
    let view = flavite.get_buffer_view(buffer_id.into(), None).unwrap();
    flavite.session.execute(SessionCommand::ApplyEdits {
        buffer_id: buffer_id.into(),
        revision: Revision::new(view.revision),
        ops: vec![flavite_buffer::undo::EditOp::new(
            flavite_syntax::text::Span::new(
                flavite_syntax::text::TextByte(6),
                flavite_syntax::text::TextByte(6),
            ),
            " mine".into(),
        )],
        undo_policy: flavite_buffer::undo::UndoPolicy::Typing,
        editor: None,
        operation: flavite
            .session
            .issue_editor_operation(
                buffer_id.into(),
                flavite
                    .session
                    .shared_buffer_snapshot(buffer_id.into(), None)
                    .map(|snapshot| snapshot.revision)
                    .unwrap_or(Revision::new(view.revision)),
                None,
            )
            .expect("fixture activation"),
        unit: None,
    });
    fs.write_new(&root.join(".external"), b"external").unwrap();
    fs.rename_replace(&root.join(".external"), &root.join("note.md"))
        .unwrap();
    watch_tx
        .send(WatcherEvent::Modified(root.join("note.md")))
        .unwrap();
    // The initial scan is complete above, so this waits only for the
    // post-open watcher event being tested.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        flavite.pump();
        events.extend(flavite.poll_events(256));
        if events
            .iter()
            .any(|delivery| matches!(delivery.event, crate::Event::ExternalChangeDetected { .. }))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
            events.iter().any(|delivery| matches!(&delivery.event, crate::Event::ExternalChangeDetected { note_path, deleted: false, .. } if note_path.ends_with("note.md"))),
            "{events:?}; backlog={:?} notices={:?}",
            flavite.drain_operation_completions().len(),
            flavite.session.drain_notices().len(),
        );
    flavite
        .session
        .notice_channel()
        .send(flavite_vault::channels::Notice::Conflict {
            note: flavite_buffer::manager::NoteRef::new(root.join("note.md")),
        });
    events.extend(flavite.poll_events(256));
    assert!(events.iter().any(|delivery| matches!(&delivery.event, crate::Event::Conflict { note_path, .. } if note_path.ends_with("note.md"))), "{events:?}");
}

#[test]
fn typed_dispatch_covers_validation_read_only_and_unknown_commands() {
    use crate::command::Invocation;
    use crate::types::Origin;

    let (mut flavite, root, _temp) = test_flavite();
    let denied = flavite.execute(
        editor_operations_fixture::admit(
            &flavite,
            Invocation::new(9, "note.open", serde_json::json!("note.md"), Origin::Plugin),
        )
        .with_capabilities(Vec::new()),
    );
    assert!(matches!(
        denied,
        ExecutionResult::Rejected(RejectedResult {
            reason: RejectionReason::CapabilityDenied,
            request_id: Some(9),
            ..
        })
    ));
    let scoped_denial = flavite.execute(
        editor_operations_fixture::admit(
            &flavite,
            Invocation::new(
                10,
                "note.save",
                serde_json::json!("outside.md"),
                Origin::Plugin,
            ),
        )
        .with_capabilities(vec![crate::Capability::WriteNotes {
            scope: crate::WriteScope::PathPrefix("notes".into()),
        }]),
    );
    assert!(matches!(
        scoped_denial,
        ExecutionResult::Rejected(RejectedResult {
            reason: RejectionReason::CapabilityDenied,
            request_id: Some(10),
            ..
        })
    ));
    let rejected = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(1, "write:note.save", serde_json::Value::Null, Origin::Gui),
    ));
    assert!(matches!(
        rejected,
        ExecutionResult::Rejected(RejectedResult {
            reason: RejectionReason::Unavailable,
            request_id: Some(1),
            ..
        })
    ));
    flavite.set_read_only(true);
    let rejected = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            2,
            "note.save",
            serde_json::to_value(root.join("note.md")).unwrap(),
            Origin::Gui,
        ),
    ));
    assert!(matches!(
        rejected,
        ExecutionResult::Rejected(RejectedResult {
            reason: RejectionReason::ReadOnly,
            ..
        })
    ));
    flavite.set_read_only(false);

    let invalid = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            3,
            "note.open",
            serde_json::json!({"bad": true}),
            Origin::Cli,
        ),
    ));
    assert!(matches!(
        invalid,
        ExecutionResult::Rejected(RejectedResult {
            reason: RejectionReason::InvalidArgs,
            request_id: Some(3),
            ..
        })
    ));

    let unknown = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(4, "does_not_exist", serde_json::Value::Null, Origin::Plugin),
    ));
    assert!(matches!(
        unknown,
        ExecutionResult::Rejected(RejectedResult {
            reason: RejectionReason::Unavailable,
            request_id: Some(4),
            ..
        })
    ));

    let opened = match flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            5,
            "note.open",
            serde_json::to_value(root.join("note.md")).unwrap(),
            Origin::Gui,
        ),
    )) {
        result @ ExecutionResult::Local(_) => result,
        ExecutionResult::Pending { request_id } => flavite.wait_for_operation(request_id),
        other => panic!("unexpected open result: {other:?}"),
    };
    let data = opened.into_success().unwrap().data;
    let buffer_id = data["buffer_id"].as_u64().unwrap();
    let closed = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            6,
            "note.close",
            serde_json::json!({ "path": root.join("note.md"), "policy": "clean" }),
            Origin::Gui,
        ),
    ));
    assert!(closed.is_success());
    assert!(matches!(
        flavite.get_buffer_view(BufferId::from(buffer_id), None),
        Err(FlaviteError::BufferNotFound(_))
    ));
}

#[test]
fn typed_dispatch_applies_edits_and_supports_undo_redo_and_reconcile() {
    use crate::command::Invocation;
    use crate::types::Origin;

    let (flavite, root, _temp) = test_flavite();
    let opened = match flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            10,
            "note.open",
            serde_json::to_value(root.join("note.md")).unwrap(),
            Origin::Gui,
        ),
    )) {
        result @ ExecutionResult::Local(_) => result,
        ExecutionResult::Pending { request_id } => flavite.wait_for_operation(request_id),
        other => panic!("unexpected open result: {other:?}"),
    };
    let opened = opened.into_success().unwrap().data;
    let id = opened["buffer_id"].as_u64().unwrap();
    let revision = opened["revision"].as_u64().unwrap();

    let applied = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            11,
            "apply_edits",
            serde_json::json!({
                "buffer_id": id,
                "revision": revision,
                "ops": [{"range": [5, 5], "replacement": "!"}]
            }),
            Origin::Gui,
        ),
    ));
    let applied = applied.into_success().unwrap().data;
    assert_eq!(applied["revision"].as_u64().unwrap(), revision + 1);

    let undone = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            12,
            "buffer.undo",
            serde_json::json!({ "buffer_id": id, "revision": applied["revision"] }),
            Origin::Gui,
        ),
    ));
    let undone = undone.into_success().expect("undo succeeds").data;
    assert_eq!(
        flavite
            .get_buffer_view(BufferId::from(id), None)
            .unwrap()
            .text,
        "hello"
    );

    let redone = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            13,
            "buffer.redo",
            serde_json::json!({ "buffer_id": id, "revision": undone["revision"] }),
            Origin::Gui,
        ),
    ));
    assert!(redone.is_success(), "redo failed: {redone:?}");
    assert_eq!(
        flavite
            .get_buffer_view(BufferId::from(id), None)
            .unwrap()
            .text,
        "hello!"
    );

    let reconciled = flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            14,
            "vault.reconcile",
            serde_json::json!({"scope": "full", "mode": "verify"}),
            Origin::Cli,
        ),
    ));
    assert!(matches!(
        reconciled,
        ExecutionResult::Pending { request_id: 14 }
    ));
    let terminal = flavite.wait_for_operation(14);
    assert!(
        matches!(terminal, ExecutionResult::Local(LocalResult::Success(LocalSuccess { request_id: 14, command_id, .. })) if command_id == "vault.reconcile")
    );
}

/// S7 concurrency net (R3): a waiter and an external drainer race for
/// one admitted operation. The api ledger must deliver the terminal
/// result to exactly ONE consumer — either the waiter returns the real
/// success (its own drain won) or the drainer holds it and the waiter
/// gets the pinned `Rejected{Unavailable}` ("not pending or has already
/// been drained"). Two successes, zero successes, or a hang fails.
#[test]
fn flavite_wait_delivers_exactly_once_under_concurrent_drain() {
    use crate::command::Invocation;
    use crate::types::Origin;
    use std::time::Duration;
    let (flavite, _root, _temp) = test_flavite();
    await_initial_reconcile(&flavite);

    let request_id = match flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            45,
            "vault.reconcile",
            serde_json::json!({"scope": "full", "mode": "verify"}),
            Origin::Cli,
        ),
    )) {
        ExecutionResult::Pending { request_id } => request_id,
        other => panic!("expected a pending reconcile: {other:?}"),
    };
    let started = std::time::Instant::now();
    let flavite_ref = &flavite;
    let waiter_done = std::sync::Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
    let (waited, drainer_holds, woke_after) = std::thread::scope(|scope| {
        let done_stamp = std::sync::Arc::clone(&waiter_done);
        let waiter = scope.spawn(move || {
            let result = flavite_ref.wait_for_operation(request_id);
            *done_stamp.lock().unwrap() = Some(std::time::Instant::now());
            result
        });
        let mut drainer_holds = false;
        let mut won_at = None;
        while !drainer_holds && !waiter.is_finished() {
            if started.elapsed() > Duration::from_secs(5) {
                panic!(
                    "concurrent drain/wait stalled; pending={:?} events={:?}",
                    flavite_ref.pending_requests.lock_recovering().len(),
                    flavite_ref.session.drain_events().len(),
                );
            }
            drainer_holds = flavite_ref
                .drain_operation_completions()
                .iter()
                .any(|completion| completion.request_id == request_id);
            if drainer_holds {
                won_at = Some(std::time::Instant::now());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let waited = waiter.join().expect("waiter thread");
        // When the drainer won, the waiter's next exit must come from
        // the drain's notify (µs), not from waking out at the tick
        // ceiling: measure it. (Without the notify edge the same test
        // measured ~20 ms — the tick — against this 5 ms bound.)
        let woke_after = match won_at {
            Some(at) => {
                let stamp = waiter_done
                    .lock()
                    .unwrap()
                    .expect("the waiter completed before the join");
                Some(if stamp > at {
                    stamp - at
                } else {
                    Duration::ZERO
                })
            }
            None => None,
        };
        (waited, drainer_holds, woke_after)
    });
    let waiter_holds = matches!(waited, ExecutionResult::Local(LocalResult::Success(_)));
    assert!(
        waiter_holds ^ drainer_holds,
        "terminal result must reach exactly one consumer: waiter={waited:?} drainer_holds={drainer_holds}"
    );
    if drainer_holds {
        assert!(
            matches!(
                &waited,
                ExecutionResult::Rejected(RejectedResult {
                    reason: RejectionReason::Unavailable,
                    ..
                })
            ),
            "the losing waiter must get the pinned unavailable rejection, got {waited:?}"
        );
        let woke_after = woke_after.expect("drainer won, so the wake was timed");
        assert!(
            woke_after < Duration::from_millis(5),
            "the losing waiter woke on the tick, not the drain notify: {woke_after:?} (tick ceiling {WAIT_TICK:?})"
        );
    }
}

/// S7 pinned semantics (t2): an unknown id and an already-drained id
/// both return `Rejected{Unavailable}` immediately — they never park
/// behind the tick. These semantics are load-bearing for the backlog
/// model, so nobody "simplifies" the wait into delegation later.
#[test]
fn flavite_wait_rejects_unknown_and_drained_immediately() {
    use std::time::Duration;
    let (flavite, root, _temp) = test_flavite();
    await_initial_reconcile(&flavite);

    // (a) Unknown id: immediate.
    let started = std::time::Instant::now();
    let unknown = flavite.wait_for_operation(999_999);
    let took = started.elapsed();
    assert!(
        matches!(
            &unknown,
            ExecutionResult::Rejected(RejectedResult {
                reason: RejectionReason::Unavailable,
                ..
            })
        ),
        "{unknown:?}"
    );
    assert!(
        took < Duration::from_millis(10),
        "unknown id must not park: took {took:?} (tick ceiling is {WAIT_TICK:?})"
    );

    // (b) Already-drained id: real pending op, drained away, then wait.
    use crate::command::Invocation;
    use crate::types::Origin;
    let request_id = match flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            46,
            "vault.reconcile",
            serde_json::json!({"scope": "full", "mode": "verify"}),
            Origin::Cli,
        ),
    )) {
        ExecutionResult::Pending { request_id } => request_id,
        other => panic!("expected a pending reconcile: {other:?}"),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut delivered = false;
    while !delivered {
        delivered = flavite
            .drain_operation_completions()
            .iter()
            .any(|completion| completion.request_id == request_id);
        assert!(
            std::time::Instant::now() < deadline,
            "reconcile never completed; events={:?}",
            flavite.session.drain_events()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let started = std::time::Instant::now();
    let after_drain = flavite.wait_for_operation(request_id);
    assert!(
        matches!(
            &after_drain,
            ExecutionResult::Rejected(RejectedResult {
                reason: RejectionReason::Unavailable,
                ..
            })
        ),
        "{after_drain:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(10),
        "the drained exit must not park: {started:?}"
    );
    let _ = root;
}

/// S7 pin (t3, the anti-delegation proof): a waiter servicing one id
/// relocates its batch siblings into the backlog instead of dropping
/// them — the very reason the api tier cannot delegate to
/// `Session::wait_for_operation` (Q5). Deterministic through the
/// supersede path: the third save admission SYNCHRONOUSLY records the
/// second save's `Superseded` completion into the Session queue before
/// the third save's worker can finish, so the waiting third operation's
/// batch provably carries the superseded sibling first, and it must
/// still be retrievable afterwards.
#[test]
fn flavite_backlog_preserves_sibling_completions() {
    use crate::command::Invocation;
    use crate::types::Origin;
    let (flavite, root, _temp) = test_flavite();
    await_initial_reconcile(&flavite);
    let note = root.join("note.md");

    let opened = match flavite.execute(editor_operations_fixture::admit(
        &flavite,
        Invocation::new(
            50,
            "note.open",
            serde_json::to_value(&note).unwrap(),
            Origin::Gui,
        ),
    )) {
        result @ ExecutionResult::Local(_) => result,
        ExecutionResult::Pending { request_id } => flavite.wait_for_operation(request_id),
        other => panic!("unexpected open result: {other:?}"),
    };
    opened.into_success().expect("open succeeds");
    let note_value = serde_json::json!(note.to_string_lossy().into_owned());

    // Three admissions with no pump between them: save #1 becomes the
    // active flight, #2 the coalesced queued successor, #3 replaces the
    // queued slot — recording `Superseded{#2 by #3}` synchronously.
    for id in 51..=53 {
        match flavite.execute(editor_operations_fixture::admit(
            &flavite,
            Invocation::new(id, "note.save", note_value.clone(), Origin::Gui),
        )) {
            ExecutionResult::Pending { request_id } => {
                assert_eq!(request_id, id, "api request id is the invocation id");
            }
            other => panic!("expected pending save {id}: {other:?}"),
        }
    }
    let third = flavite.wait_for_operation(53);
    assert!(
        matches!(&third, ExecutionResult::Local(LocalResult::Success(_))),
        "third save must terminate successfully: {third:?}"
    );

    // The superseded sibling survived the relocation into the backlog.
    let superseded = flavite.wait_for_operation(52);
    assert!(
        matches!(
            superseded,
            ExecutionResult::Superseded {
                request_id: 52,
                by_request: 53,
            }
        ),
        "backlog must preserve the unrelated sibling completion: {superseded:?}"
    );
    // …to exactly one consumer: it is no longer in the drain batch.
    assert!(
        !flavite
            .drain_operation_completions()
            .iter()
            .any(|completion| completion.request_id == 52),
        "a backlog-served result must not be delivered twice"
    );
}

#[test]
fn session_result_conversion_serializes_every_outcome_shape() {
    use crate::session::{CommandResult, SessionResult};
    use flavite_buffer::revision::{BufferId, Revision};
    use flavite_vault::types::{Epoch, Generation, ReconcileSummary};

    let (flavite, _root, _temp) = test_flavite();
    let buffer = BufferId::from(17);
    let revision = Revision::new(3);
    let successes = [
        CommandResult::NoteOpened {
            buffer_id: buffer,
            revision,
        },
        CommandResult::NoteClosed,
        CommandResult::EditsApplied {
            buffer_id: buffer,
            new_revision: revision,
            movement: None,
            after_selections: None,
            unit: None,
        },
        CommandResult::NoteSaved {
            buffer_id: buffer,
            saved_revision: revision,
            path: PathBuf::from("a.md"),
            hash: vec![1, 2],
            epoch: Epoch::new(4),
            generation: Generation::new(5),
        },
        CommandResult::ReconcileComplete {
            summary: ReconcileSummary::new(1, 2, 3),
        },
        CommandResult::UndoPerformed {
            buffer_id: buffer,
            new_revision: revision,
            movement: None,
        },
        CommandResult::RedoPerformed {
            buffer_id: buffer,
            new_revision: revision,
            movement: None,
        },
        CommandResult::ConflictResolved,
        CommandResult::RecoveryRestored {
            buffer_id: buffer,
            revision,
        },
    ];
    for result in successes {
        assert!(
            flavite
                .convert_session_result(SessionResult::Success(result), 20)
                .is_success()
        );
    }

    assert!(matches!(
        flavite.convert_session_result(SessionResult::Pending { request_id: 21 }, 20),
        ExecutionResult::Pending { request_id: 20 }
    ));
    assert!(
        matches!(flavite.convert_session_result(SessionResult::Error { message: "failure".into() }, 20), ExecutionResult::Local(LocalResult::Error(LocalError { code, .. })) if code == "session_error")
    );
    assert!(
        matches!(flavite.convert_session_result(SessionResult::Conflict { path: PathBuf::from("a.md") }, 20), ExecutionResult::Local(LocalResult::Error(LocalError { code, .. })) if code == "conflict")
    );
    assert!(
        matches!(flavite.convert_session_result(SessionResult::ActionRequired { code: "confirm", data: Some("details".into()) }, 20), ExecutionResult::ActionRequired { request_id: 20, code, data: Some(serde_json::Value::String(message)) } if code == "confirm" && message == "details")
    );
    assert!(
        matches!(flavite.convert_session_result(SessionResult::ActionRequired { code: "confirm", data: None }, 20), ExecutionResult::ActionRequired { request_id: 20, code, data: None } if code == "confirm")
    );
    assert!(matches!(
        flavite.convert_session_result(
            SessionResult::Superseded {
                request_id: 22,
                by_request: 23
            },
            20
        ),
        ExecutionResult::Superseded {
            request_id: 20,
            by_request: 23
        }
    ));
    let merge = SessionResult::MergeReady {
        path: PathBuf::from("a.md"),
        buffer_id: buffer,
        revision,
        disk_hash: [9; 32],
        result: flavite_vault::merge::MergeResult {
            merged: None,
            conflicts: vec![flavite_vault::merge::MergeConflict {
                base_start_line: 1,
                base_end_line: 2,
                mine: vec!["mine".into()],
                theirs: vec!["theirs".into()],
            }],
        },
    };
    let converted = flavite
        .convert_session_result(merge, 24)
        .into_success()
        .unwrap();
    assert_eq!(converted.data["conflicts"][0]["mine"][0], "mine");
    assert_eq!(converted.data["disk_hash"].as_str().unwrap().len(), 64);
}
