use super::*;

#[test]
fn self_heal_rebuilds_when_the_cache_is_structurally_inconsistent() {
    // S2-T5 (D10): any structural inconsistency (hashes/line starts/
    // buffer line count) rebuilds from scratch on the next sync, and the
    // layout stays correct.
    let text = "one\ntwo\nthree\nfour\nfive\n";
    let viewport = Viewport {
        first_line: 1,
        visible_lines: 1,
        ..Viewport::default()
    };
    let mut state = EditorState::default();
    let shaped = state.sync_shaped(&DocumentText::from(text), 1, viewport, 300.0);
    let expected_visible = shaped.visible.to_owned();
    // Corrupt a structural invariant: drop one hash entry.
    state.shaping.as_mut().expect("cache").line_hashes.pop();
    let healed = state.sync_shaped(&DocumentText::from(text), 1, viewport, 300.0);
    assert_eq!(
        healed.visible, expected_visible,
        "self-heal restores the band"
    );
    let cache = state.shaping.as_ref().expect("cache");
    let expected = expected_buffer_line_count(&cache.band.visible);
    assert_eq!(cache.line_hashes.len(), expected);
    assert_eq!(cache.buffer.lines.len(), expected);
    // The healed cache is structurally consistent again.
    assert!(EditorState::shaping_structurally_consistent(cache));
}

use proptest::prelude::*;

#[derive(Debug, Clone)]
enum TestOp {
    Insert { at: usize, ch: char },
    Delete { at: usize, len: usize },
    InsertNewline { at: usize },
    Scroll { first_line: usize },
    Resize { width: f32 },
}

fn floor_char_boundary(text: &str, mut at: usize) -> usize {
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn apply_test_op(text: &mut String, op: &TestOp) {
    match op {
        TestOp::Insert { at, ch } => {
            let at = floor_char_boundary(text, (*at).min(text.len()));
            text.insert(at, *ch);
        }
        TestOp::InsertNewline { at } => {
            let at = floor_char_boundary(text, (*at).min(text.len()));
            text.insert(at, '\n');
        }
        TestOp::Delete { at, len } => {
            let at = floor_char_boundary(text, (*at).min(text.len()));
            let mut end = (at + *len).min(text.len());
            while end < text.len() && !text.is_char_boundary(end) {
                end += 1;
            }
            text.drain(at..end);
        }
        TestOp::Scroll { .. } | TestOp::Resize { .. } => {}
    }
}

fn markdownish_base() -> impl Strategy<Value = String> {
    let line = prop_oneof![
        "[A-Za-z]{0,24}",
        Just("[[tag]]".to_owned()),
        Just("é漢😀".to_owned()),
        Just("x y z".to_owned()),
        Just("".to_owned()),
    ];
    prop::collection::vec(line, 3..14)
        .prop_map(|lines| lines.join("\n"))
        .prop_flat_map(|text| {
            let with_ending = format!("{text}\n");
            prop::bool::ANY.prop_map(move |newline| {
                if newline {
                    with_ending.clone()
                } else {
                    text.clone()
                }
            })
        })
}

fn op_strategy() -> impl Strategy<Value = TestOp> {
    prop_oneof![
        (0..2048usize, prop::char::range('a', 'z')).prop_map(|(at, ch)| TestOp::Insert { at, ch }),
        (0..2048usize, 0..64usize).prop_map(|(at, len)| TestOp::Delete { at, len }),
        (0..2048usize).prop_map(|at| TestOp::InsertNewline { at }),
        (0..512usize).prop_map(|first_line| TestOp::Scroll { first_line }),
        (60.0_f32..1400.0).prop_map(|width| TestOp::Resize { width }),
    ]
}

/// A lossless layout-run signature for the persistent-vs-fresh
/// equivalence comparison (S2-T2).
type RunSignature = (usize, usize, f32, f32, f32, Vec<(f32, f32, usize, usize)>);

fn run_signature(run: cosmic_text::LayoutRun<'_>) -> RunSignature {
    (
        run.line_i,
        run.glyphs.len(),
        run.line_top,
        run.line_y,
        run.line_w,
        run.glyphs
            .iter()
            .map(|glyph| (glyph.x, glyph.w, glyph.start, glyph.end))
            .collect(),
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

    /// S2-T2 (R1): the persistent buffer's layout equals a freshly built
    /// buffer for the same state after randomized edits, scrolls, and
    /// resizes — at every step.
    #[test]
    fn persistent_vs_fresh_layout_equivalence(
        base in markdownish_base(),
        ops in prop::collection::vec(op_strategy(), 8..48),
    ) {
        let mut text = base;
        let mut state = EditorState::default();
        let mut revision = 1u64;
        let mut viewport = Viewport {
            first_line: 0,
            visible_lines: 3,
            ..Viewport::default()
        };
        let mut width = 300.0_f32;
        for op in &ops {
            match op {
                TestOp::Scroll { first_line } => viewport.first_line = *first_line,
                TestOp::Resize { width: new_width } => width = *new_width,
                _ => apply_test_op(&mut text, op),
            }
            revision += 1;
            let view = EditorView::from(&test_view(&text, 1));
            state.reconcile(&view, &HashMap::new());
            let shaped = state.sync_shaped(&DocumentText::from(text.as_str()), revision, viewport, width);
            let fresh = shape_text(shaped.visible, width, TypeMetrics::default());
            let runs_persistent: Vec<_> = shaped
                .buffer
                .layout_runs()
                .map(run_signature)
                .collect();
            let runs_fresh: Vec<_> = fresh.layout_runs().map(run_signature).collect();
            assert_eq!(
                runs_persistent,
                runs_fresh,
                "layout divergence at revision {revision} (op {op:?}, band {}-{})",
                shaped.band_start,
                shaped.band_start + (shaped.line_starts.len()),
            );
            let lines_persistent: Vec<_> = shaped
                .buffer
                .lines
                .iter()
                .map(cosmic_text::BufferLine::text)
                .collect();
            let lines_fresh: Vec<_> = fresh.lines.iter().map(cosmic_text::BufferLine::text).collect();
            assert_eq!(lines_persistent, lines_fresh, "line texts diverge");
        }
    }
}

/// Legacy whole-band paint oracle (S3-T1/T3): the pre-S3 mid-line slice's
/// painted logical lines — lines whose start falls inside the old
/// `paint_text` slice (kept only as the test oracle).
fn legacy_painted_lines(
    visible: &str,
    starts: &[usize],
    source_start: usize,
    runs: &[cosmic_text::LayoutRun<'_>],
) -> Vec<usize> {
    let visible_end = source_start
        + runs
            .iter()
            .map(|run| {
                let start = starts.get(run.line_i).copied().unwrap_or(visible.len());
                let end = run.glyphs.iter().map(|glyph| glyph.end).max().unwrap_or(0);
                start + end
            })
            .max()
            .unwrap_or(0);
    let paint_len = visible_end.saturating_sub(source_start).min(visible.len());
    starts
        .iter()
        .enumerate()
        .filter(|&(_, &start)| start < paint_len)
        .map(|(index, _)| index)
        .collect()
}

/// The draw path's visible-run filter (mirror of `draw`).
fn visible_runs<'a>(
    buffer: &'a ShapingBuffer,
    paint_offset: f32,
    paint_height: f32,
    line_height: f32,
) -> Vec<cosmic_text::LayoutRun<'a>> {
    buffer
        .layout_runs()
        .filter(|run| {
            let top = run.line_top - paint_offset;
            top < paint_height && top + line_height > 0.0
        })
        .collect()
}

/// S3-T1 + S3-T3: the per-line painted set equals the legacy band-slice
/// painted set up to one trailing partial line — never an earlier line
/// (FR-3/R9).
fn assert_painted_matches_legacy_within_trailing_line(
    state: &mut EditorState,
    text: &str,
    revision: u64,
    viewport: Viewport,
    width: f32,
    paint_height: f32,
    line_height: f32,
) {
    let doc = DocumentText::from(text);
    let shaped = state.sync_shaped(&doc, revision, viewport, width);
    let paint_offset = shaped.paint_offset(viewport);
    let legacy_runs = visible_runs(shaped.buffer, paint_offset, paint_height, line_height);
    let spans = band_line_spans(shaped.buffer, shaped.line_starts.len(), line_height);
    // The legacy full-band paragraph included (clipped) lines fully above
    // the viewport; the per-line paint does not paint them. For an
    // apples-to-apples comparison, restrict the legacy set to the lines
    // intersecting the paint window (the visible ones).
    let legacy = legacy_painted_lines(
        shaped.visible,
        shaped.line_starts,
        shaped.source_start,
        &legacy_runs,
    )
    .into_iter()
    .filter(|&index| {
        let (top, height) = spans[index];
        let top_viewport = top - paint_offset;
        top_viewport < paint_height && top_viewport + height > 0.0
    })
    .collect::<Vec<_>>();
    let painted = painted_line_indices(&spans, paint_offset, paint_height);
    // Difference is allowed only at the window edges (top/bottom partial
    // lines): strip the common interior, then at most one extra line may
    // remain at either end — a mid-list divergence (an earlier line
    // painted differently) leaves more, and fails.
    let mut a = painted.clone();
    let mut b = legacy.clone();
    while a.first() == b.first() && !a.is_empty() {
        a.remove(0);
        b.remove(0);
    }
    while a.last() == b.last() && !a.is_empty() {
        a.pop();
        b.pop();
    }
    assert!(
        a.len() <= 1 && b.len() <= 1,
        "painted {painted:?} vs legacy {legacy:?} (interior mismatch {a:?}/{b:?})"
    );
    assert!(painted.iter().all(|&i| i < shaped.line_starts.len()));
}

#[test]
fn painted_lines_match_the_legacy_slice_within_whole_line_granularity() {
    for (text, first_line, visible, ratio) in [
        ("one\ntwo\nthree\nfour\nfive", 2usize, 1usize, 1.0f32),
        ("one\ntwo\nthree\nfour\nfive", 0, 3, 2.0),
        ("a\n\nb\n\nc\n\nd", 1, 2, 0.7),
        ("line\n".repeat(40).as_str(), 17, 5, 1.3),
        ("雪é漢😀\n".repeat(12).as_str(), 3, 4, 1.0),
        ("", 0, 1, 1.0),
    ] {
        let viewport = Viewport {
            first_line,
            visible_lines: visible,
            ..Viewport::default()
        };
        let line_height = TypeMetrics::default().line_height;
        let paint_height = visible as f32 * line_height * ratio;
        let mut state = EditorState::default();
        assert_painted_matches_legacy_within_trailing_line(
            &mut state,
            text,
            1,
            viewport,
            300.0,
            paint_height,
            line_height,
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 25, ..ProptestConfig::default() })]

    /// S3-T3 (R9): randomized viewports/heights never diverge on an
    /// earlier line — only the trailing partial line may differ.
    #[test]
    fn painted_content_differs_from_legacy_only_by_a_trailing_partial_line(
        base in markdownish_base(),
        first_line in 0usize..64,
        visible in 1usize..12,
        height_ratio in 0.4f32..20.0,
    ) {
        let viewport = Viewport {
            first_line,
            visible_lines: visible,
            ..Viewport::default()
        };
        let line_height = TypeMetrics::default().line_height;
        let paint_height = visible as f32 * line_height * height_ratio;
        let mut state = EditorState::default();
        assert_painted_matches_legacy_within_trailing_line(
            &mut state, &base, 1, viewport, 300.0, paint_height, line_height,
        );
    }
}

#[test]
fn per_line_paragraphs_wrap_identically_to_the_band() {
    // S3-T2: a wrapped line painted standalone wraps to the same visual
    // rows the band layout reports for that line.
    let text = format!("{}\nshort\n", "word ".repeat(60));
    let width = 120.0_f32;
    let viewport = Viewport {
        first_line: 0,
        visible_lines: 2,
        ..Viewport::default()
    };
    let mut state = EditorState::default();
    let shaped = state.sync_shaped(&DocumentText::from(text.as_str()), 1, viewport, width);
    let line_index = 0usize;
    let line_content = band_line_content(shaped.visible, shaped.line_starts, line_index);
    let standalone = shape_text(&line_content, width, TypeMetrics::default());
    let band_rows: Vec<_> = shaped
        .buffer
        .layout_runs()
        .filter(|run| run.line_i == line_index)
        .map(|run| run_signature(run))
        .collect();
    let standalone_rows: Vec<_> = standalone.layout_runs().map(run_signature).collect();
    assert!(
        band_rows.len() >= 3,
        "the long line wraps into several rows (got {})",
        band_rows.len()
    );
    assert_eq!(standalone_rows, band_rows, "per-line wrap equals band wrap");
    // Selection across the wrapped line: the caret hit-testing already
    // resolves through ShapedView; assert the rows map to the same
    // logical line (geometry identity).
    assert!(band_rows.iter().all(|(line, ..)| *line == line_index));
}

#[test]
fn headless_paint_double_bounds_paragraph_keys_across_keystrokes() {
    // S3-T4 (R2): with per-line granularity and iced's per-frame trim,
    // the paint double's paragraph keys stay bounded by the band. Run
    // 200 keystrokes (one mid-band char edit each) and track the live
    // key set under per-frame LRU trim (mirrors iced `Cache::trim`).
    let base = (0..200u32)
        .map(|index| format!("line {index:03} alpha beta gamma delta epsilon zeta eta theta\n"))
        .collect::<String>();
    let width = 800.0_f32;
    let viewport = Viewport {
        first_line: 50,
        visible_lines: 15,
        ..Viewport::default()
    };
    let line_height = TypeMetrics::default().line_height;
    let paint_height = 15.0 * line_height;
    let base_view = EditorView::from(&test_view(&base, 1));
    let mut text = base.clone();
    let mut state = EditorState::default();
    let mut live: std::collections::HashMap<(String, u32), u64> = std::collections::HashMap::new();
    let mut max_live = 0usize;
    let mut band_lines = 1usize;
    for frame in 0..200u64 {
        let line = 50 + (frame as usize % 100);
        let marker = format!("line {line:03}");
        let at = text.find(&marker).expect("marker line") + marker.len();
        let replacement = if frame % 2 == 0 { 'X' } else { 'x' };
        text.replace_range(at..at + 1, &replacement.to_string());
        let view = EditorView {
            revision: 2 + frame,
            text: flavite_buffer::chunks::DocumentText::from(text.as_str()),
            ..base_view.clone()
        };
        state.reconcile(&view, &HashMap::new());
        let shaped = state.sync_shaped(
            &DocumentText::from(text.as_str()),
            view.revision,
            viewport,
            width,
        );
        band_lines = shaped.line_starts.len();
        let paint_offset = shaped.paint_offset(viewport);
        let spans = band_line_spans(shaped.buffer, band_lines, line_height);
        let painted = painted_line_indices(&spans, paint_offset, paint_height);
        assert!(
            painted.len() <= band_lines,
            "painted per frame ≤ band lines"
        );
        live.clear();
        for index in painted {
            let key = (
                band_line_content(shaped.visible, shaped.line_starts, index),
                spans[index].1.to_bits(),
            );
            live.insert(key, frame);
        }
        max_live = max_live.max(live.len());
    }
    assert!(
        max_live <= 2 * band_lines + 8,
        "paragraph-key live set {max_live} exceeds 2×band+8"
    );
}

#[test]
fn ime_preedit_is_transient_and_commit_emits_one_edit() {
    let view = EditorView::from(&test_view("hello", 12));
    let mut state = EditorState::default();
    state.selections.replace_with("hello", &[(2, 2)], 0);
    assert_eq!(
        state.input_method_event(&view, &input_method::Event::Opened),
        None
    );
    assert!(!state.is_composing(), "an open IME without preedit is idle");
    assert_eq!(
        state.input_method_event(
            &view,
            &input_method::Event::Preedit("にほん".into(), Some(0..9)),
        ),
        None
    );
    assert!(state.is_composing());
    assert_eq!(state.composition.as_ref().unwrap().preedit, "にほん");
    // winit clears preedit immediately before its commit event. That clear
    // must not end the composition or lose the captured replacement span.
    assert_eq!(
        state.input_method_event(&view, &input_method::Event::Preedit(String::new(), None)),
        None
    );
    let action = state
        .input_method_event(&view, &input_method::Event::Commit("日本語".into()))
        .expect("one committed edit");
    let (_, revision, edits) = action.as_edit().expect("edit action");
    assert_eq!(revision, view.revision);
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].range, Span::new(TextByte(2), TextByte(2)));
    assert_eq!(edits[0].replacement, "日本語");
    assert_eq!(state.selections.caret(), 2 + "日本語".len());
    assert!(!state.is_composing());
}

#[test]
fn cancelled_ime_composition_never_changes_the_document() {
    let view = EditorView::from(&test_view("hello", 12));
    let mut state = EditorState {
        focused: true,
        ime_active: true,
        ..EditorState::default()
    };
    state.selections.replace_with("hello", &[(3, 3)], 0);
    state.input_method_event(&view, &input_method::Event::Opened);
    state.input_method_event(
        &view,
        &input_method::Event::Preedit("pinyin".into(), Some(0..6)),
    );
    assert!(state.is_composing());
    assert_eq!(
        state.input_method_event(&view, &input_method::Event::Closed),
        None
    );
    assert!(!state.is_composing());
    assert!(state.ime_active);
    assert_eq!(state.selections.caret(), 3);

    // Switching the input method back on while the editor retains focus
    // must start a new composition without a second pointer click.
    state.input_method_event(&view, &input_method::Event::Opened);
    state.input_method_event(
        &view,
        &input_method::Event::Preedit("かな".into(), Some(0..2)),
    );
    assert!(state.is_composing());
    let committed = state
        .input_method_event(&view, &input_method::Event::Commit("仮名".into()))
        .expect("reopened IME commits through one guarded edit");
    let (_, _, edits) = committed.as_edit().expect("edit action");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].range, Span::new(TextByte(3), TextByte(3)));
    assert_eq!(edits[0].replacement, "仮名");
    assert_eq!(state.selections.caret(), 3 + "仮名".len());
    assert!(!state.is_composing());
}

#[test]
fn host_operation_observes_the_focused_editor_caret_and_composition() {
    let view = EditorView::from(&test_view("text", 12));
    let mut state = EditorState {
        buffer_id: Some(view.buffer_id),
        revision: Some(view.revision),
        selections: {
            let mut s = EditorSelections::default();
            s.replace_with("text", &[(1, 2)], 0);
            s
        },
        focused: true,
        composition: Some(Composition {
            start: 2,
            end: 2,
            preedit: "かな".into(),
            selection: None,
        }),
        ..EditorState::default()
    };
    let mut operation = inspect_focused_editor();
    operation.custom(None, Rectangle::with_size(Size::ZERO), &mut state);
    match operation.finish() {
        iced::advanced::widget::operation::Outcome::Some(Some(snapshot)) => {
            assert_eq!(snapshot.buffer_id, view.buffer_id);
            assert_eq!(snapshot.revision, view.revision);
            assert_eq!(snapshot.caret, 2);
            assert_eq!(snapshot.selection, (1, 2));
            assert!(snapshot.focused);
            assert!(snapshot.composing);
        }
        _ => panic!("focused editor snapshot was not returned"),
    }
}

#[test]
fn accessibility_selection_operation_updates_live_editor_and_blocks_ime() {
    let view = EditorView::from(&test_view("text", 12));
    let mut state = EditorState {
        buffer_id: Some(view.buffer_id),
        revision: Some(view.revision),
        focused: false,
        ..EditorState::default()
    };
    state.selections.replace_with("text", &[(2, 2)], 0);
    let mut operation = set_focused_editor_selection(view.buffer_id, view.revision, 1, 4);
    operation.custom(None, Rectangle::with_size(Size::ZERO), &mut state);
    assert_eq!(state.selection(), (1, 4));
    assert!(state.focused);
    assert!(matches!(
        operation.finish(),
        iced::advanced::widget::operation::Outcome::Some(Some(snapshot))
            if snapshot.caret == 4 && snapshot.selection == (1, 4)
    ));

    state.composition = Some(Composition {
        start: 0,
        end: 0,
        preedit: "かな".into(),
        selection: None,
    });
    let mut blocked = set_focused_editor_selection(view.buffer_id, view.revision, 0, 0);
    blocked.custom(None, Rectangle::with_size(Size::ZERO), &mut state);
    assert_eq!(state.selection(), (1, 4));
    assert!(matches!(
        blocked.finish(),
        iced::advanced::widget::operation::Outcome::Some(None)
    ));
}

#[test]
fn accessibility_focus_operation_is_bound_to_buffer_revision() {
    let view = EditorView::from(&test_view("text", 12));
    let mut state = EditorState {
        buffer_id: Some(view.buffer_id),
        revision: Some(view.revision),
        focused: false,
        ..EditorState::default()
    };
    state.selections.replace_with("text", &[(3, 1)], 0);
    let mut stale = focus_editor(view.buffer_id, view.revision + 1, None);
    stale.custom(None, Rectangle::with_size(Size::ZERO), &mut state);
    assert!(!state.focused);
    assert!(matches!(
        stale.finish(),
        iced::advanced::widget::operation::Outcome::Some(None)
    ));

    let mut current = focus_editor(view.buffer_id, view.revision, None);
    current.custom(None, Rectangle::with_size(Size::ZERO), &mut state);
    assert!(state.focused);
    assert!(state.ime_active);
    assert_eq!(state.selection(), (1, 3));
    assert!(matches!(
        current.finish(),
        iced::advanced::widget::operation::Outcome::Some(Some(snapshot))
            if snapshot.buffer_id == view.buffer_id && snapshot.revision == view.revision
    ));
}

#[test]
fn keymap_respects_platform_command_modifiers_and_text() {
    assert_eq!(
        key_action(&Key::Character("z".into()), Modifiers::CTRL, None),
        KeyAction::Undo
    );
    assert_eq!(
        key_action(&Key::Named(Named::Enter), Modifiers::empty(), None),
        KeyAction::Newline
    );
    assert_eq!(
        key_action(&Key::Character("e".into()), Modifiers::empty(), Some("é")),
        KeyAction::Insert
    );
}

#[test]
fn autocomplete_selection_emits_revision_guarded_link_insert() {
    let view = test_view("[[In", 97);
    let widget = EditorWidget::new(&view, |action| action).with_candidates(Arc::from([
        CompletionCandidate::new("notes/inbox", "Inbox"),
        CompletionCandidate::new("Ideas", "Ideas"),
    ]));
    let mut state = EditorState::default();
    let text = view.text.clone();
    state
        .selections
        .replace_with(&text, &[(text.len(), text.len())], 0);
    state.open_autocomplete(0);
    state.autocomplete_query = "In".into();
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    assert!(widget.autocomplete_key(&mut state, &Key::Named(Named::Enter), &mut shell));
    drop(shell);
    assert_eq!(messages.len(), 1);
    assert!(matches!(&messages[0], EditorAction::Complete {
            buffer_id: 97, expected_revision: 11, start: 0, end: 4,
            prefix, candidate,
        } if prefix == "[[In" && candidate.target == "notes/inbox"));
    assert_eq!(
        state.selections.caret(),
        4,
        "completion waits for the semantic acknowledgement"
    );
    assert!(state.autocomplete_start.is_none());
}

#[test]
fn autocomplete_create_row_opens_unresolved_note_for_creation() {
    let view = test_view("[[New", 103);
    let widget = EditorWidget::new(&view, |action| action)
        .with_candidates(Arc::from([CompletionCandidate::new("Ideas", "Ideas")]));
    let mut state = EditorState::default();
    let text = view.text.clone();
    state
        .selections
        .replace_with(&text, &[(text.len(), text.len())], 0);
    state.open_autocomplete(0);
    state.autocomplete_query = "New note".into();
    state.autocomplete_selected = 0; // no matching notes, so the create row is selected
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);

    assert!(widget.autocomplete_key(&mut state, &Key::Named(Named::Enter), &mut shell));
    drop(shell);

    assert_eq!(messages.len(), 1);
    let navigation = messages[0].navigation().expect("create navigation");
    assert_eq!(navigation.target, "New note");
    assert!(navigation.create_if_unresolved);
    assert_eq!(navigation.span, Span::new(TextByte(0), TextByte(5)));
    assert!(state.autocomplete_start.is_none());
}

#[test]
fn link_insert_supports_readable_aliases_and_opt_in_stable_form() {
    let mut candidate = CompletionCandidate::new("notes/concepts", "Concepts");
    candidate.stable_id = Some("01J9ZK".into());
    let format = |candidate: &CompletionCandidate, stable: bool| {
        flavite_syntax::link_format::format_candidate_link(
            &candidate.target,
            &candidate.title,
            candidate.stable_id.as_deref(),
            stable,
        )
    };
    assert_eq!(format(&candidate, false), "[[notes/concepts|Concepts]]");
    assert_eq!(format(&candidate, true), "[[id:01J9ZK|Concepts]]");
}

#[test]
fn link_activation_emits_target_syntax_and_never_opens_embeds_as_notes() {
    let text = "[[Ideas#Plan|Ideas]] ![[diagram.png]]";
    let parsed = flavite_syntax::pulldown_glue::parse_normalized(text).unwrap();
    let spans = crate::links::spans_from_pulldown(parsed).0;
    let view = EditorView {
        buffer_id: 88,
        revision: 15,
        text: text.into(),
        path: std::path::PathBuf::from("source.md"),
        state: flavite_buffer::state::BufferState::Clean,
        last_edit: None,
    };
    let action = link_action_at(&view, &spans, 4).expect("link activation");
    assert!(matches!(
        action,
        EditorAction::Navigate {
            buffer_id: 88,
            expected_revision: 15,
            ..
        }
    ));
    let navigation = action.navigation().expect("navigation action");
    assert_eq!(navigation.target, "Ideas");
    assert_eq!(navigation.alias.as_deref(), Some("Ideas"));
    assert_eq!(navigation.anchor.as_deref(), Some("Plan"));
    assert!(navigation.create_if_unresolved);
    assert!(link_action_at(&view, &spans, text.find("diagram").unwrap()).is_none());
}

#[test]
fn cosmic_text_hit_test_returns_utf8_boundary() {
    let text = "a🧑🏽‍💻e\u{301}";
    let byte = hit_test_visible(text, 0, 1, 45.0, 4.0, 200.0);
    assert!(text.is_char_boundary(byte));
}

#[test]
fn cosmic_text_layout_contains_the_editor_text() {
    let text = "Heading\n\nbody\n\n- item\n- final visual editor input";
    let shaped = shape_text(text, 400.0, TypeMetrics::default());
    let runs = shaped.layout_runs().collect::<Vec<_>>();
    assert!(!runs.is_empty());
    assert!(runs.iter().any(|run| run.text == "Heading"));
    let starts = shape_line_starts(text);
    let (_, y) = caret_position(&runs, text, &starts, text.len(), 0.0);
    assert_eq!(y, runs.last().expect("non-empty layout").line_top);
}
