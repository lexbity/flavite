use super::paint::{
    command_preview_rects, hit_test_visible, keyboard_input_blocked, line_bounds, line_start_byte,
    link_action_at, logical_line_count, match_preview_rects, paint_members, per_glyph_decorations,
    slice_lines,
};
use super::shaping::{
    band_line_content, band_line_spans, bridge_structure_spans, expected_buffer_line_count,
    painted_line_indices,
};
use super::*;
use crate::viewport::{next_grapheme_boundary, prev_grapheme_boundary};
use flavite_buffer::state::BufferState;
use flavite_syntax::text::{Span, TextByte};

#[test]
fn command_outlines_cover_only_the_affected_shaped_glyphs_and_visible_newlines() {
    let text = "abcdef\n\n雪e\u{301}";
    let metrics = TypeMetrics::default();
    let shaped = shape_text(text, 300.0, metrics);
    let runs = shaped.layout_runs().collect::<Vec<_>>();
    let starts = shape_line_starts(text);
    let rects = command_preview_rects(text, 100, &starts, &runs, 102..104, metrics, 0.0);
    assert!(!rects.is_empty());
    for run in &runs {
        let line = 100 + line_start_byte(text, run.line_i);
        for glyph in run.glyphs {
            let center = Point::new(
                glyph.x + glyph.w / 2.0,
                run.line_top + metrics.line_height / 2.0,
            );
            assert_eq!(
                rects.iter().any(|rect| rect.contains(center)),
                line + glyph.end > 102 && line + glyph.start < 104
            );
        }
    }
    let blank_line = command_preview_rects(text, 100, &starts, &runs, 107..108, metrics, 0.0);
    assert_eq!(
        blank_line.len(),
        1,
        "an empty line's newline has a visible cell"
    );
    assert!(blank_line[0].width > 0.0);
    assert!(
        command_preview_rects(text, 100, &starts, &runs, 0..50, metrics, 0.0).is_empty(),
        "offscreen source does not create paint primitives"
    );

    let wrapped = shape_text("one two three four five", 50.0, metrics);
    let runs = wrapped.layout_runs().collect::<Vec<_>>();
    let rects = command_preview_rects(
        "one two three four five",
        0,
        &shape_line_starts("one two three four five"),
        &runs,
        0..23,
        metrics,
        0.0,
    );
    assert!(
        rects.iter().any(|rect| rect.y > 0.0),
        "a wrapped line's outline follows its actual rows"
    );
}

#[test]
fn paint_window_borrows_only_visible_members_at_every_cardinality() {
    let source = "abcdefghi\n".repeat(10_000);
    let metrics = TypeMetrics::default();
    let visible = &source[..49];
    let shaped = shape_text(visible, 300.0, metrics);
    let runs = shaped.layout_runs().collect::<Vec<_>>();
    let mut observed = None;
    for count in [100, 1_000, 10_000] {
        let raw = (0..count)
            .map(|index| flavite_buffer::selection::RawSelection {
                id: Some(index as u32),
                anchor: index * 10,
                head: index * 10,
            })
            .collect();
        let (set, _) =
            flavite_buffer::selection::SelectionSet::normalize(&source, raw, Some(0)).unwrap();
        let members = paint_members(set.members(), 0, 49);
        assert_eq!(members.len(), 5);
        assert!(
            std::ptr::eq(members.as_ptr(), set.members().as_ptr()),
            "paint borrows rather than clones the set"
        );
        let ranges = flavite_edit_context::effect::implicit_ranges(
            &source,
            members,
            flavite_edit_context::ContextCommand::Cut,
        );
        let starts = shape_line_starts(visible);
        let primitives: usize = ranges
            .into_iter()
            .map(|range| {
                command_preview_rects(visible, 0, &starts, &runs, range, metrics, 0.0).len()
            })
            .sum();
        assert!(primitives > 0);
        if let Some(previous) = observed {
            assert_eq!(
                primitives, previous,
                "offscreen selections add no primitives"
            );
        }
        observed = Some(primitives);
    }
}

#[test]
fn match_preview_outlines_cover_their_spans_and_stay_viewport_bounded() {
    let text = "TODO one\nTODO two\n";
    let metrics = TypeMetrics::default();
    let shaped = shape_text(text, 300.0, metrics);
    let runs = shaped.layout_runs().collect::<Vec<_>>();
    let starts = shape_line_starts(text);
    let spans = [(0, 4), (9, 13)];
    let rects = match_preview_rects(text, 0, &starts, &runs, &spans, metrics, 0.0);
    assert!(!rects.is_empty());
    // Every glyph inside a span has a covering outline; glyphs outside
    // spans never do.
    for run in &runs {
        let line_start = line_start_byte(text, run.line_i);
        for glyph in run.glyphs {
            let center = Point::new(
                glyph.x + glyph.w / 2.0,
                run.line_top + metrics.line_height / 2.0,
            );
            let inside = spans.iter().any(|&(start, end)| {
                line_start + glyph.end > start && line_start + glyph.start < end
            });
            assert_eq!(
                rects.iter().any(|rect| rect.contains(center)),
                inside,
                "glyph at {}",
                line_start + glyph.start
            );
        }
    }
    // Off-screen spans produce no primitives.
    assert!(match_preview_rects(text, 100, &starts, &runs, &[(0, 4)], metrics, 0.0).is_empty());
    // An empty list never paints.
    assert!(match_preview_rects(text, 0, &starts, &runs, &[], metrics, 0.0).is_empty());
}
use iced::advanced::widget::Operation as _;

#[test]
fn new_source_receipt_restores_focus_and_selection_after_an_old_pointer_release() {
    let original = EditorView::from(&test_view("abcdef", 77));
    let mut state = EditorState::default();
    let snapshot = |revision, sequence, at, focused| EditorInteractionSnapshot {
        buffer_id: 77,
        revision,
        sequence,
        caret: at,
        selection: (at, at),
        selections: vec![[0, at.min(at), at]],
        primary: 0,
        viewport_anchor: 0,
        focused,
        composing: false,
    };
    EditorWidget::from_view(original.clone(), |action| action)
        .with_initial_interaction(snapshot(original.revision, 40, 0, false))
        .synchronize(&mut state);
    state.interaction_sequence = 100;
    state.focused = false;
    let mut restored = original;
    restored.revision += 1;
    restored.text = "xyabcdef".into();
    let widget = EditorWidget::from_view(restored.clone(), |action| action)
        .with_initial_interaction(snapshot(restored.revision, 41, 4, true));
    widget.synchronize(&mut state);
    assert!(state.focused);
    assert_eq!(state.selections.caret(), 4);
    assert_eq!(
        state.interaction_sequence, 100,
        "native sequence cannot go backwards"
    );
    state.selections.replace_with("xyabcdef", &[(6, 6)], 0);
    state.focused = false;
    widget.synchronize(&mut state);
    assert_eq!(
        state.selections.caret(),
        6,
        "resolver-only refresh cannot overwrite newer pointer state"
    );
    assert!(!state.focused);
}

#[test]
fn word_and_line_clicks_extend_as_units_in_both_directions() {
    let text = "one café three\nnext line\n";
    let mut state = EditorState::default();
    state.select_click(text, 6, mouse::click::Kind::Double, false, false);
    assert_eq!(state.selection(), (4, 9));
    state.extend_pointer_selection(text, 11);
    assert_eq!(state.selection(), (4, 15));
    state.extend_pointer_selection(text, 1);
    assert_eq!(state.selection(), (0, 9));
    state.select_click(text, 6, mouse::click::Kind::Triple, false, false);
    assert_eq!(state.selection(), (0, 16));
    state.extend_pointer_selection(text, 18);
    assert_eq!(state.selection(), (0, text.len()));
    state.select_click(text, 2, mouse::click::Kind::Single, false, false);
    state.select_click(text, 18, mouse::click::Kind::Single, true, false);
    assert_eq!(state.selection(), (2, 18));
}

#[test]
fn completion_dismisses_when_its_source_prefix_or_selection_changes() {
    let mut state = EditorState::default();
    for text in [
        "first word",
        "[[target]]",
        "[[target\nnext",
        "[[target|label",
        "[[target#heading",
    ] {
        state.open_autocomplete(0);
        state
            .selections
            .replace_with(text, &[(text.len(), text.len())], 0);
        state.refresh_completion(text);
        assert!(state.autocomplete_start.is_none(), "{text:?}");
    }
    state.open_autocomplete(0);
    state.selections.replace_with("[[café", &[(5, 5)], 0);
    state.refresh_completion("[[café");
    // A caret at a UTF-8 scalar boundary inside the target remains valid.
    assert_eq!(state.autocomplete_query, "caf");
    state.selections.replace_with("[[café", &[(0, 0)], 0);
    state.refresh_completion("[[café");
    assert!(state.autocomplete_start.is_none());
}

#[test]
fn editor_keymap_covers_vertical_and_word_actions() {
    // Workspace splitting uses Ctrl+Alt+arrows and must reach the shell.
    assert_eq!(
        key_action(
            &Key::Named(Named::ArrowRight),
            Modifiers::CTRL | Modifiers::ALT,
            None
        ),
        KeyAction::Ignore
    );
    for (key, expected) in [
        (Named::ArrowUp, KeyAction::Up),
        (Named::ArrowDown, KeyAction::Down),
        (Named::PageUp, KeyAction::PageUp),
        (Named::PageDown, KeyAction::PageDown),
    ] {
        assert_eq!(
            key_action(&Key::Named(key), Modifiers::SHIFT, None),
            expected
        );
    }
    let word = if cfg!(target_os = "macos") {
        Modifiers::ALT
    } else {
        Modifiers::CTRL
    };
    for (key, expected) in [
        (Named::ArrowLeft, KeyAction::PreviousWord),
        (Named::ArrowRight, KeyAction::NextWord),
        (Named::Backspace, KeyAction::BackspaceWord),
        (Named::Delete, KeyAction::DeleteWord),
    ] {
        assert_eq!(
            key_action(&Key::Named(key), word | Modifiers::SHIFT, None),
            expected
        );
    }
}

#[test]
fn synchronization_preserves_metrics_and_resolver_snapshot_until_changed() {
    let view = EditorView::from(&test_view("[[target]]", 7));
    let verdicts = Arc::new(HashMap::from([("target".into(), LinkResolution::Resolved)]));
    let widget = EditorWidget::from_view(view.clone(), |action| action)
        .with_view_key(77, 1)
        .with_type_metrics(TypeMetrics::for_font_size(24.0))
        .with_link_resolutions(verdicts.clone());
    let mut state = EditorState::default();
    widget.synchronize(&mut state);
    assert_eq!(state.type_metrics.font_size, 24.0);
    assert_eq!(state.link_spans[0].resolution, LinkResolution::Resolved);
    for _ in 0..10 {
        widget.synchronize(&mut state);
        assert!(Arc::ptr_eq(
            state.resolution_snapshot.as_ref().unwrap(),
            &verdicts
        ));
        assert_eq!(state.link_spans[0].resolution, LinkResolution::Resolved);
    }
    let empty = EditorWidget::from_view(view, |action| action).with_view_key(77, 1);
    empty.synchronize(&mut state);
    assert_eq!(state.link_spans[0].resolution, LinkResolution::Unresolved);
}

#[test]
fn restoring_an_unmeasured_editor_preserves_the_host_scroll_anchor() {
    let view = long_view(40);
    let mut state = EditorState::default();
    state.reconcile(&view, &HashMap::new());
    let text = view.text.materialize();
    let caret = text.find("line 8").unwrap();
    state.restore_interaction(
        &view.text,
        &text,
        EditorInteractionSnapshot {
            sequence: 1,
            buffer_id: view.buffer_id,
            revision: view.revision,
            caret,
            selection: (caret, caret),
            selections: vec![[0, caret, caret]],
            primary: 0,
            viewport_anchor: 0,
            focused: true,
            composing: false,
        },
    );
    assert_eq!(
        state.viewport.first_line, 0,
        "sidebar docking must not scroll a fresh one-row viewport to the caret"
    );
    assert_eq!(state.selections.caret(), caret);
}

#[test]
fn reconcile_keeps_a_user_scroll_that_leaves_the_caret() {
    let view = long_view(200);
    let mut state = EditorState::default();
    state.reconcile(&view, &HashMap::new());
    assert_eq!(state.last_ensured_caret, 0);

    // The user wheels away from the caret at line 0; the very next
    // reconcile (same caret) must not snap the viewport back.
    state.viewport.first_line = 100;
    state.reconcile(&view, &HashMap::new());
    assert_eq!(state.viewport.first_line, 100);

    // Moving the caret re-anchors around the caret again.
    let far = "line 150\n".len() * 150;
    let text = view.text.materialize();
    state.selections.replace_with(&text, &[(far, far)], 0);
    state.reconcile(&view, &HashMap::new());
    assert!(state.viewport.first_line >= 140);
    assert_eq!(state.last_ensured_caret, state.selections.caret());
}

#[test]
fn indexed_slices_match_source_slices_after_reload_and_empty_lines() {
    let mut state = EditorState::default();
    for (revision, text) in ["", "é\n\n🧑🏽‍💻\n", "no newline", "a\rb\nc\r\n"]
        .into_iter()
        .enumerate()
    {
        let mut view = long_view(0);
        view.revision = revision as u64;
        view.text = flavite_buffer::chunks::DocumentText::from(text);
        state.reconcile(&view, &HashMap::new());
        assert_eq!(view.text.line_count(), logical_line_count(text));
        for first_line in [0, 1, 3, 999] {
            for lines in [0, 1, 3] {
                let viewport = Viewport {
                    first_line,
                    visible_lines: lines,
                    ..Viewport::default()
                };
                assert_eq!(
                    state.slice_lines(&view.text, first_line, lines),
                    slice_lines(text, first_line, lines),
                    "{first_line}+{lines} of {text:?}"
                );
                // The band always covers the clamped viewport start.
                let count = view.text.line_count();
                let (band_start, band_lines) = band_window(viewport, count);
                let first = viewport.first_line.min(count.saturating_sub(1));
                assert!(band_start <= first && first < band_start + band_lines);
                assert!(band_lines >= 1);
            }
        }
    }
}

#[test]
fn clearing_link_verdicts_invalidates_previous_resolutions() {
    let mut view = long_view(0);
    view.text = "[[target]]".into();
    let mut state = EditorState::default();
    state.reconcile(
        &view,
        &HashMap::from([("target".into(), LinkResolution::Resolved)]),
    );
    assert_eq!(state.link_spans[0].resolution, LinkResolution::Resolved);
    state.reconcile(&view, &HashMap::new());
    assert_eq!(state.link_spans[0].resolution, LinkResolution::Unresolved);
    state.reconcile(&view, &HashMap::new());
    assert_eq!(state.link_spans[0].resolution, LinkResolution::Unresolved);
}

#[test]
fn scrollbar_geometry_maps_first_line_across_the_track() {
    let (track_y, track_height, thumb_y, thumb_height, max_first) =
        scrollbar_geometry(500.0, 200, 20, 0);
    assert_eq!(max_first, 180);
    assert_eq!(thumb_y, track_y);
    assert!(thumb_height >= 24.0);
    assert!(thumb_height < track_height);
    let (_ty, _th, bottom_y, _bh, _mf) = scrollbar_geometry(500.0, 200, 20, 180);
    assert!(bottom_y > thumb_y);
    // The thumb always stays inside the track.
    assert!(bottom_y + thumb_height <= track_y + track_height + 0.01);
    // Out-of-range first lines clamp.
    let (_, _, _, _, clamped_max) = scrollbar_geometry(500.0, 200, 20, 999);
    assert_eq!(clamped_max, 180);
}

fn key_press() -> iced::Event {
    iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
        key: iced::keyboard::Key::Character("a".into()),
        modified_key: iced::keyboard::Key::Character("a".into()),
        physical_key: iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::KeyA),
        location: iced::keyboard::Location::Standard,
        modifiers: Modifiers::default(),
        text: Some("a".into()),
        repeat: false,
    })
}

#[test]
fn input_gating_never_blocks_pointer_events() {
    let mouse_press =
        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left));
    let mouse_move = iced::Event::Mouse(iced::mouse::Event::CursorMoved {
        position: Point::new(1.0, 1.0),
    });
    // Modal-overlay and find-focus flags suppress keyboard/IME input
    // only; mouse selection must stay live in every combination.
    for input_enabled in [true, false] {
        for keyboard_enabled in [true, false] {
            assert!(
                !keyboard_input_blocked(input_enabled, keyboard_enabled, &mouse_press),
                "pointer press blocked by (input={input_enabled}, keyboard={keyboard_enabled})"
            );
            assert!(
                !keyboard_input_blocked(input_enabled, keyboard_enabled, &mouse_move),
                "pointer move blocked by (input={input_enabled}, keyboard={keyboard_enabled})"
            );
        }
    }
    // Keyboard input is blocked by either flag.
    assert!(keyboard_input_blocked(false, true, &key_press()));
    assert!(keyboard_input_blocked(true, false, &key_press()));
    assert!(!keyboard_input_blocked(true, true, &key_press()));
}

#[test]
fn persistent_shaping_reuses_the_buffer_and_moves_the_band_by_splice() {
    let text = "one\ntwo\nthree\nfour\nfive";
    let viewport = Viewport {
        first_line: 2,
        visible_lines: 1,
        ..Viewport::default()
    };
    let mut state = EditorState::default();
    let shaped = state.sync_shaped(&DocumentText::from(text), 1, viewport, 300.0);
    let buffer_ptr = shaped.buffer as *const ShapingBuffer;
    // The band spans one viewport of margin around the viewport.
    assert_eq!(shaped.band_start, 1);
    assert_eq!(shaped.visible, "two\nthree\nfour\n");
    assert_eq!(shaped.source_start, text.find("two").unwrap());
    // Same revision + band: fresh path — identical buffer object.
    let again = state.sync_shaped(&DocumentText::from(text), 1, viewport, 300.0);
    assert!(std::ptr::eq(buffer_ptr, again.buffer));
    // Wheeling inside the band reuses the cached buffer; line offsets
    // resolve through the band's line starts.
    let scrolled = Viewport {
        first_line: 3,
        ..viewport
    };
    let scrolled_view = state.sync_shaped(&DocumentText::from(text), 1, scrolled, 300.0);
    assert!(std::ptr::eq(buffer_ptr, scrolled_view.buffer));
    assert_eq!(
        scrolled_view.source_start + scrolled_view.line_offset(2),
        text.find("four").unwrap()
    );
    // Leaving the band moves it by splice — the SAME buffer object persists
    // (only its lines change).
    let far = Viewport {
        first_line: 0,
        ..viewport
    };
    let moved = state.sync_shaped(&DocumentText::from(text), 1, far, 300.0);
    assert!(std::ptr::eq(buffer_ptr, moved.buffer));
    assert_eq!(moved.band_start, 0);
    assert_eq!(moved.visible, "one\ntwo\n");
    // A different revision (keystroke) splices in place — same buffer.
    let swapped = "axe\nbee\nceded\nfall\ngate";
    assert_eq!(swapped.len(), text.len());
    let revised = state.sync_shaped(&DocumentText::from(swapped), 2, viewport, 300.0);
    assert!(std::ptr::eq(buffer_ptr, revised.buffer));
    assert_eq!(revised.visible, "bee\nceded\nfall\n");
    // A different width rebuilds (new buffer).
    state.sync_shaped(&DocumentText::from(swapped), 2, viewport, 301.0);
    assert_eq!(
        state.shaping.as_ref().expect("cached").width_bits,
        301.0_f32.to_bits()
    );
}

#[test]
fn splice_replaces_exactly_one_line_on_a_single_char_insert() {
    // S2-T1: a mid-band single-character insert splices exactly one
    // `BufferLine`; every other line keeps its text (and therefore its
    // shaped cache).
    let text = "alpha\nbeta\ngamma\ndelta\n";
    let viewport = Viewport {
        first_line: 1,
        visible_lines: 1,
        ..Viewport::default()
    };
    let mut state = EditorState::default();
    let first = state.sync_shaped(&DocumentText::from(text), 1, viewport, 300.0);
    let before: Vec<String> = first
        .buffer
        .lines
        .iter()
        .map(|line| line.text().to_owned())
        .collect();
    let edited = "alpha\nbeXta\ngamma\ndelta\n";
    let second = state.sync_shaped(&DocumentText::from(edited), 2, viewport, 300.0);
    let after: Vec<String> = second
        .buffer
        .lines
        .iter()
        .map(|line| line.text().to_owned())
        .collect();
    assert_eq!(before.len(), after.len());
    let changed = before.iter().zip(&after).filter(|(a, b)| a != b).count();
    assert_eq!(changed, 1, "exactly one BufferLine replaced");
    assert_eq!(after[1], "beXta");
    assert_eq!(second.visible, "alpha\nbeXta\ngamma\n");
}

#[test]
fn band_travel_constructs_entering_lines_once_and_removes_exiting_lines() {
    // S2-T3: band travel splices band ends — entering lines are
    // constructed, exiting lines are removed, and re-entry reconstructs.
    let text = "a\nb\nc\nd\ne\nf\n";
    // Top band [0,6) (full doc): 6 content lines + trailing empty.
    let top = Viewport {
        first_line: 0,
        visible_lines: 3,
        ..Viewport::default()
    };
    // Bottom band clamps to [2,6): 4 content lines + trailing empty.
    let bottom = Viewport {
        first_line: 5,
        visible_lines: 3,
        ..Viewport::default()
    };
    let mut state = EditorState::default();
    {
        let s = state.sync_shaped(&DocumentText::from(text), 1, top, 300.0);
        assert_eq!(s.band_start, 0);
        assert_eq!(s.visible, "a\nb\nc\nd\ne\nf\n");
    }
    {
        let s = state.sync_shaped(&DocumentText::from(text), 1, bottom, 300.0);
        assert_eq!(s.band_start, 2);
        assert_eq!(s.visible, "c\nd\ne\nf\n");
    }
    let stats = &state.shaping.as_ref().expect("cache").stats;
    assert!(stats.removed >= 2, "exiting lines removed: {stats:?}");
    // Re-entering the top band constructs the entering lines again.
    {
        let s = state.sync_shaped(&DocumentText::from(text), 1, top, 300.0);
        assert_eq!(s.band_start, 0);
        assert_eq!(s.visible, "a\nb\nc\nd\ne\nf\n");
    }
    let stats = &state.shaping.as_ref().expect("cache").stats;
    assert!(
        stats.constructed >= 2,
        "entering lines constructed: {stats:?}"
    );
}

fn long_view(lines: usize) -> EditorView {
    let mut text = String::new();
    for index in 0..lines {
        text.push_str(&format!("line {index}\n"));
    }
    EditorView {
        buffer_id: 1,
        revision: 1,
        text: flavite_buffer::chunks::DocumentText::from(text.as_str()),
        path: std::path::PathBuf::from("long.md"),
        state: BufferState::Clean,
        last_edit: None,
    }
}

fn test_view(text: &str, buffer_id: u64) -> BufferView {
    BufferView {
        buffer_id,
        revision: 11,
        text: text.to_owned(),
        base_hash: Vec::new(),
        state: flavite_buffer::state::BufferState::Clean,
        path: std::path::PathBuf::from("note.md"),
        source_format: flavite_api::SourceFormat::utf8(),
    }
}
mod part2;
mod part3;
