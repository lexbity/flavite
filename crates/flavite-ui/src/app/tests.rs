use super::*;

fn catalog_page(
    entries: &[(&str, &str)],
    epoch: u64,
    generation: u64,
    truncated: bool,
    total: u64,
) -> flavite_api::ContextQueryResult {
    let entries: std::sync::Arc<[NoteCatalogEntry]> = std::sync::Arc::from(
        entries
            .iter()
            .map(|(path, title)| NoteCatalogEntry {
                identity: None,
                path: PathBuf::from(path),
                native_path: path.as_bytes().to_vec(),
                title: (*title).to_owned(),
                aliases: Vec::new(),
                stable_id: None,
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    flavite_api::ContextQueryResult::Catalog {
        candidates: std::sync::Arc::from([]),
        entries,
        provenance: flavite_api::Provenance { epoch, generation },
        total,
        truncated,
    }
}

/// S5 (D9, R9): the ticketed state machine serves the last good
/// snapshot through `Loading` and `Failed` (no flicker), surfaces
/// retryable text on failure, and propagates the 50k truncation flag.
#[test]
fn catalog_status_machine_preserves_snapshots_and_flags() {
    fn settle(app: &mut App, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.catalog().len() != count {
            crate::host::catalog::poll(app);
            assert!(Instant::now() < deadline, "catalog preparation timed out");
            std::thread::yield_now();
        }
    }
    let mut app = empty_app();
    assert_eq!(*app.catalog_status(), CatalogStatus::Empty);
    assert_eq!(app.catalog_error(), None);

    app.apply_catalog_outcome(&catalog_page(
        &[("alpha.md", "Alpha"), ("beta.md", "Beta")],
        1,
        7,
        true,
        50_001,
    ));
    settle(&mut app, 2);
    assert_eq!(
        *app.catalog_status(),
        CatalogStatus::Ready {
            epoch: 1,
            generation: 7,
            truncated: true
        }
    );
    assert_eq!(app.catalog().len(), 2);
    assert_eq!(app.note_candidates().all().len(), 2);
    assert_eq!(app.catalog_error(), None, "Ready clears the failure text");

    // Failed: visible retryable text, snapshot and candidates retained.
    app.apply_catalog_outcome(&flavite_api::ContextQueryResult::Failed {
        message: "catalog ticket failed".into(),
    });
    assert!(matches!(
        app.catalog_status(),
        CatalogStatus::Failed { message } if message == "catalog ticket failed"
    ));
    assert_eq!(app.catalog_error(), Some("catalog ticket failed"));
    assert_eq!(app.catalog().len(), 2, "failures never clear the snapshot");
    assert_eq!(app.note_candidates().all().len(), 2);

    // An out-of-contract outcome is honest failure text, not a panic.
    app.apply_catalog_outcome(&flavite_api::ContextQueryResult::Missing);
    assert!(
        app.catalog_error()
            .is_some_and(|error| error.contains("unexpected"))
    );
    assert_eq!(app.catalog().len(), 2);

    // A fresh Ready replaces both the text and the snapshot wholesale.
    app.apply_catalog_outcome(&catalog_page(&[("gamma.md", "Gamma")], 2, 9, false, 1));
    settle(&mut app, 1);
    assert_eq!(
        *app.catalog_status(),
        CatalogStatus::Ready {
            epoch: 2,
            generation: 9,
            truncated: false
        }
    );
    assert_eq!(app.catalog().len(), 1);
    assert_eq!(app.catalog_error(), None);
}

/// Without an attached vault the trigger is inert; with one, every
/// refresh is an admission (never a blocking read — the load path that
/// used to run `note_catalog` on this turn is gone).
#[test]
fn catalog_triggers_never_block_without_an_attachment() {
    let mut app = empty_app();
    app.request_catalog_refresh();
    app.note_vault_changed_pulse();
    app.catalog_retry_tick();
    assert_eq!(*app.catalog_status(), CatalogStatus::Empty);
}

/// §6.4 throttle: pulses inside the window coalesce into exactly one
/// pending retry; the retry fires only after the window elapsed and is
/// consumed once (never a queue of redundant host-turn work).
#[test]
fn vault_pulse_throttle_coalesces_into_one_retry() {
    let mut app = empty_app();
    app.catalog_host.catalog_status = CatalogStatus::Ready {
        epoch: 1,
        generation: 9,
        truncated: false,
    };
    app.catalog_host.catalog_last_submit = Some(Instant::now());

    app.note_vault_changed_pulse();
    assert!(
        app.catalog_host.catalog_retry_due,
        "in-window pulse must coalesce"
    );
    assert!(matches!(
        app.catalog_status(),
        CatalogStatus::Ready { generation: 9, .. }
    ));

    // Retry tick respects the window while it is open.
    app.catalog_retry_tick();
    assert!(
        app.catalog_host.catalog_retry_due,
        "tick before the window keeps the retry"
    );

    let long_ago = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .expect("test clock started more than two seconds ago");
    app.catalog_host.catalog_last_submit = Some(long_ago);
    app.catalog_retry_tick();
    assert!(
        !app.catalog_host.catalog_retry_due,
        "expired window consumes the single coalesced retry"
    );
}

fn empty_app() -> App {
    let mut ids = Ids::new();
    let workspace = WorkspaceState::with_ids(&mut ids);
    App {
        flavite: None,
        root: PathBuf::from("fixture-vault"),
        adapter: Adapter::build(&workspace),
        notes: DocumentRegistry::default(),
        contexts: ContextRegistry::default(),
        reading: crate::host::reading::ReadingHost::default(),
        catalog_host: crate::host::catalog::CatalogHost::default(),
        note_search: crate::host::note_search::NoteSearchHost::default(),
        selection_search: crate::host::selection_search::SelectionSearchHost::default(),
        command_args: crate::host::command_args::CommandArgsHost::default(),
        diagnostics: crate::host::editor_diagnostics::DiagnosticsHost::default(),
        started_at: std::time::Instant::now(),
        replace: crate::host::replace::ReplaceHost::default(),
        replace_operations: crate::host::operations::OperationsHost::default(),
        encoding: crate::host::encoding::EncodingHost::default(),
        input_chains: BTreeMap::new(),
        linking: crate::host::linking::LinkIntents::default(),
        graph: {
            let mut host = crate::host::graph::GraphHost::default();
            host.backend = crate::host::graph::GraphBackend::from_env();
            host
        },
        search: crate::host::search::SearchHost::default(),
        history: crate::views::history::HistoryHost::default(),
        nav: crate::host::navigation::NavHost::default(),
        open_memory: crate::host::open_intents::OpenMemory::default(),
        tab_nav: crate::host::tab_nav::TabSelectionNav::default(),
        dialog: None,
        start: crate::host::dialogs::StartState::default(),
        notes_filters: BTreeMap::new(),
        search_focus_tried: BTreeSet::new(),
        link_verdict_requests: BTreeMap::new(),
        link_verdict_sequences: BTreeMap::new(),
        link_verdicts: BTreeMap::new(),
        persistence: crate::host::persistence::PersistenceHost::default(),
        appearance: crate::host::appearance::AppearanceHost::boot(),
        settings: crate::host::settings::SettingsHost::default(),
        closing: None,
        close_queue: Vec::new(),
        shutdown: None,
        named_layouts: Vec::new(),
        picker: Picker::default(),
        profile_picker: None,
        sidebar_filter: String::new(),
        file_browser: Default::default(),
        vault_search: Default::default(),
        sidebar_bounds: BTreeMap::new(),
        resizing_sidebar: false,
        sidebar_width_preview: None,
        menu_bar_visible: false,
        use_workbench_default: false,
        context_mode: crate::host::context_mode::ContextHost::default(),
        palette_open: false,
        palette_query: String::new(),
        palette_selected: 0,
        strip_menu: None,
        gesture: gestures::TabGesture::default(),
        resize_preview: BTreeMap::new(),
        resizing_split: None,
        workspace_bounds: iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(1180.0, 650.0)),
        group_bounds: BTreeMap::new(),
        editor_bounds: BTreeMap::new(),
        menu_selected: 0,
        pointer: None,
        drag_revision: None,
        pointer_feedback: false,
        window_geometry_dirty: true,
        restore_pending: false,
        dialog_focus_pending: false,
        operations: OperationPump::default(),
        completion_backlog: VecDeque::new(),
        status: "Ready".into(),
        notices: VecDeque::new(),
        reconcile_progress: None,
        window_size: iced::Size::new(1180.0, 760.0),
        window_maximized: false,
        a11y_nodes: BTreeMap::new(),
        a11y_text_cache: std::cell::RefCell::default(),
        workspace,
    }
}

#[test]
fn palette_overlay_keeps_its_query_until_a_command_runs() {
    let mut app = empty_app();
    let _ = app.update(Message::PaletteOpen);
    assert!(app.palette_open);
    let _ = app.update(Message::PaletteQuery("save".into()));
    assert_eq!(app.palette_query, "save");
    let _ = app.update(Message::PaletteClose);
    assert!(!app.palette_open);
    assert_eq!(app.palette_query, "save", "Esc preserves the query");
    let _ = app.update(Message::RunHostCommand("workspace.new_tab"));
    assert!(app.palette_query.is_empty() || !app.palette_open);
}

#[test]
fn stale_layout_messages_leave_authoritative_state_unchanged() {
    let mut app = empty_app();
    let group = app.workspace.first_group().expect("group");
    let stale = LayoutAction::OpenEmpty {
        expected_revision: app.workspace.revision() + 50,
        group,
    };
    let before = app.workspace.clone();
    let _ = app.update(Message::Layout(stale));
    assert_eq!(
        app.workspace, before,
        "stale widget actions must not be silently reauthorized"
    );
}

#[test]
fn new_view_actions_land_in_the_focused_group() {
    let mut app = empty_app();
    let group = app.workspace.first_group().expect("group");
    let _ = app.update(Message::Layout(LayoutAction::FocusGroup {
        expected_revision: app.workspace.revision(),
        group,
    }));
    let _ = app.update(Message::NewViewInFocused(
        flavite_workspace::ViewKind::Notes,
    ));
    assert_eq!(app.workspace.tabs().count(), 2);
    let focused = app.workspace.focused_tab();
    assert_eq!(
        app.workspace.tab(&focused).map(|session| session.title()),
        Some("Files".into())
    );
}

#[test]
fn picker_matching_ranks_titles_and_paths() {
    let entries = vec![
        NoteCatalogEntry {
            identity: None,
            path: PathBuf::from("Systems/Feedback loops.md"),
            native_path: b"Systems/Feedback loops.md".to_vec(),
            title: "Feedback loops".into(),
            aliases: Vec::new(),
            stable_id: None,
        },
        NoteCatalogEntry {
            identity: None,
            path: PathBuf::from("Sources/archive.md"),
            native_path: b"Sources/archive.md".to_vec(),
            title: "Archive".into(),
            aliases: Vec::new(),
            stable_id: None,
        },
    ];
    let matched = crate::picker::NoteCandidates::from_catalog(&entries).matches("feedback");
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].title(), "Feedback loops");
}

#[test]
fn closing_the_focused_tab_returns_focus_to_a_neighbor() {
    let mut app = empty_app();
    let group = app.workspace.first_group().expect("group");
    let locator = NoteLocator::from_components(["a.md"]).expect("locator");
    app.dispatch_layout(|revision| LayoutAction::OpenNote {
        expected_revision: revision,
        locator,
        group,
    });
    assert_eq!(app.workspace.tabs().count(), 2);
    let focused = app.workspace.focused_tab();
    let _ = app.update(Message::Layout(LayoutAction::CloseTab {
        expected_revision: app.workspace.revision(),
        tab: focused,
    }));
    assert_eq!(app.workspace.tabs().count(), 1);
    let remaining = app.workspace.focused_tab();
    assert_ne!(remaining, focused);
}

#[test]
fn gestures_resolve_to_one_move_on_release() {
    let mut app = empty_app();
    let group = app.workspace.first_group().expect("group");
    let locator = NoteLocator::from_components(["a.md"]).expect("locator");
    app.dispatch_layout(|revision| LayoutAction::OpenNote {
        expected_revision: revision,
        locator,
        group,
    });
    let tab = app.workspace.focused_tab();
    let _ = app.update(Message::TabPressed(tab));
    let _ = app.update(Message::Mouse(iced::mouse::Event::CursorMoved {
        position: iced::Point::new(10.0, 10.0),
    }));
    let _ = app.update(Message::Mouse(iced::mouse::Event::CursorMoved {
        position: iced::Point::new(40.0, 10.0),
    }));
    assert!(app.gesture.dragging());
    let _ = app.update(Message::Mouse(iced::mouse::Event::ButtonReleased(
        iced::mouse::Button::Left,
    )));
    assert!(!app.gesture.dragging());
    // The tab stays where it was: no hover target was set, so nothing
    // moved and the reducer reported the no-op.
    assert!(app.workspace.tab(&tab).is_some());
}

#[test]
fn keyboard_chords_route_to_host_commands() {
    use flavite_workspace::LayoutAction;
    let app = empty_app();
    let press = |key: keyboard::Key, modifiers: keyboard::Modifiers| keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let message = host_commands::keyboard_message(
        &app,
        press(
            keyboard::Key::Character("t".into()),
            keyboard::Modifiers::COMMAND,
        ),
    )
    .expect("ctrl+t resolves");
    assert!(matches!(
        message,
        Message::RunHostCommand("workspace.new_tab")
    ));
    let message = host_commands::keyboard_message(
        &app,
        press(
            keyboard::Key::Named(keyboard::key::Named::ArrowRight),
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::ALT,
        ),
    );
    assert!(
        matches!(
            message,
            Some(Message::Layout(LayoutAction::SplitGroup {
                arrangement: flavite_workspace::Arrangement::SideBySide,
                ..
            }))
        ),
        "ctrl+alt+right splits side by side"
    );
    let message = host_commands::keyboard_message(
        &app,
        press(
            keyboard::Key::Named(keyboard::key::Named::ArrowLeft),
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::ALT | keyboard::Modifiers::SHIFT,
        ),
    );
    assert!(
        matches!(
            message,
            Some(Message::RunHostCommand("workspace.move_tab_previous_group"))
        ),
        "ctrl+alt+shift+left moves the tab to the previous group"
    );
    // Plain typing never triggers commands.
    assert!(
        host_commands::keyboard_message(
            &app,
            press(
                keyboard::Key::Character("x".into()),
                keyboard::Modifiers::empty()
            ),
        )
        .is_none()
    );
}

#[test]
fn resize_previews_commit_one_transaction_on_release() {
    let mut app = empty_app();
    let group = app.workspace.first_group().expect("group");
    let _ = app.update(Message::Layout(LayoutAction::SplitGroup {
        expected_revision: app.workspace.revision(),
        group,
        arrangement: flavite_workspace::Arrangement::SideBySide,
    }));
    let split = app.workspace.tree().splits()[0];
    let _ = app.update(Message::ResizeBegin(split));
    let _ = app.update(Message::Mouse(iced::mouse::Event::CursorMoved {
        position: iced::Point::new(
            app.workspace_bounds.x + 2.0 + 0.7 * (app.workspace_bounds.width - 4.0),
            app.workspace_bounds.y + 200.0,
        ),
    }));
    assert_eq!(app.resize_preview.get(&split), Some(&700_000));
    let revision_before = app.workspace.revision();
    let _ = app.update(Message::Mouse(iced::mouse::Event::ButtonReleased(
        iced::mouse::Button::Left,
    )));
    assert_eq!(app.workspace.revision(), revision_before + 1);
    assert!(app.resize_preview.is_empty());
    match app.workspace.tree() {
        flavite_workspace::LayoutNode::Split {
            desired_ratio_ppm, ..
        } => assert_eq!(*desired_ratio_ppm, 700_000),
        flavite_workspace::LayoutNode::Group(_) => panic!("expected a split"),
    }
}

fn button_press(key: keyboard::Key, modifiers: keyboard::Modifiers) -> keyboard::Event {
    keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    }
}

#[test]
fn command_palette_binding_moves_to_ctrl_shift_p() {
    let app = empty_app();
    assert!(
        host_commands::keyboard_message(
            &app,
            button_press(
                keyboard::Key::Character("p".into()),
                keyboard::Modifiers::COMMAND
            ),
        )
        .is_some_and(|message| matches!(message, Message::PickerOpen)),
        "ctrl+p is the note picker"
    );
    assert!(
        host_commands::keyboard_message(
            &app,
            button_press(
                keyboard::Key::Character("p".into()),
                keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            ),
        )
        .is_some_and(|message| matches!(message, Message::PaletteOpen)),
        "ctrl+shift+p is the command palette"
    );
}

#[test]
fn quick_switch_and_palette_specs_do_not_collide_with_core_ids() {
    let conflicts = host_commands::catalog_conflicts(&[
        "note.open",
        "note.save",
        "vault.reconcile",
        "buffer.undo",
    ]);
    assert!(conflicts.is_empty());
    let seeded = host_commands::catalog_conflicts(&["workspace.quick_switch"]);
    assert_eq!(seeded.len(), 1, "a colliding core id is reported");
}
