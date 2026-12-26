use super::*;
use proptest::prelude::*;

/// Keep `tracing` callsite interest at `sometimes()` process-wide so scoped
/// `with_default(Recording(...))` subscribers in the observability tests work
/// under parallel execution.
///
/// `tracing` caches callsite interest on first registration. Without a global
/// default subscriber, whichever parallel test first touches `render.scan` or
/// `render.shaping` registers that callsite with `NoSubscriber` ⇒
/// `Interest::never()`, permanently disabling it for the scoped recorder —
/// CI saw alternating "missing render.scan" and "missing render.shaping"
/// flakes. A no-op global default with `Interest::sometimes()` plus a rebuild
/// of the cached interest lets `with_default` re-consult `enabled()` per test.
fn install_permissive_tracing_default() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        struct Permissive;
        impl tracing::subscriber::Subscriber for Permissive {
            fn register_callsite(
                &self,
                _metadata: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::sometimes()
            }
            fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
                false
            }
            fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }
            fn event(&self, _event: &tracing::Event<'_>) {}
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
            fn clone_span(&self, _span: &tracing::span::Id) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
        }
        tracing::subscriber::set_global_default(Permissive)
            .expect("no other test sets a global tracing default");
        tracing::callsite::rebuild_interest_cache();
    });
}

#[test]
fn cosmic_text_layout_wraps_long_lines() {
    let shaped = shape_text("abcdefghij", 24.0, TypeMetrics::default());
    assert!(shaped.layout_runs().count() > 1);
}

#[test]
fn caret_moves_by_grapheme_clusters() {
    let text = "a🧑🏽‍💻e\u{301}";
    let end = text.len();
    assert_eq!(prev_grapheme_boundary(text, TextByte(end)).0, "a🧑🏽‍💻".len());
    assert_eq!(next_grapheme_boundary(text, TextByte(1)).0, "a🧑🏽‍💻".len());
}

#[test]
fn keyed_views_restore_lower_sequences_without_inheriting_shared_buffer_carets() {
    let view = EditorView::from(&test_view("abcdef", 77));
    let snapshot = |sequence, caret| EditorInteractionSnapshot {
        sequence,
        buffer_id: view.buffer_id,
        revision: view.revision,
        caret,
        selection: (caret, caret),
        selections: vec![[0, caret, caret]],
        primary: 0,
        viewport_anchor: 0,
        focused: true,
        composing: false,
    };
    let first: iced::Element<'_, EditorAction> =
        EditorWidget::from_view(view.clone(), |action| action)
            .with_view_key(1, 1)
            .with_initial_interaction(snapshot(10, 1))
            .into();
    let mut tree = Tree::new(&first);
    first.as_widget().diff(&mut tree);
    assert_eq!(tree.state.downcast_ref::<EditorState>().caret(), 1);
    let second: iced::Element<'_, EditorAction> =
        EditorWidget::from_view(view.clone(), |action| action)
            .with_view_key(2, 1)
            .with_initial_interaction(snapshot(1, 5))
            .into();
    second.as_widget().diff(&mut tree);
    assert_eq!(tree.state.downcast_ref::<EditorState>().caret(), 5);
    let reopened: iced::Element<'_, EditorAction> =
        EditorWidget::from_view(view.clone(), |action| action)
            .with_view_key(2, 2)
            .with_initial_interaction(snapshot(1, 3))
            .into();
    reopened.as_widget().diff(&mut tree);
    assert_eq!(tree.state.downcast_ref::<EditorState>().caret(), 3);
}

#[test]
fn s1_observability_emits_render_spans_for_scan_and_shaping() {
    install_permissive_tracing_default();
    // RFC-0008 S1-T1 (render half): the widget emits `render.scan` on
    // revision reconcile and `render.shaping` on shaping. `render.paint`
    // emits on the real render path (driven by the S3 headless-renderer
    // double); the other FR-10 phases are asserted by the flavite-ui
    // keystroke-spans integration test.
    struct Recording(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);
    // `Interest::sometimes()` (not `always`): callsite interest is cached
    // process-wide on first touch — `always` from a parallel test could
    // poison the callsite to `never` for this scoped recorder, making
    // span assertions race-dependent (observed flakes). `sometimes`
    // re-consults `enabled()` against the current scoped dispatch.
    impl tracing::subscriber::Subscriber for Recording {
        fn register_callsite(
            &self,
            _metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            self.0
                .lock()
                .expect("recorder lock")
                .push(attrs.metadata().name());
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, _event: &tracing::Event<'_>) {}
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
        fn clone_span(&self, _span: &tracing::span::Id) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
    }

    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    tracing::subscriber::with_default(Recording(recorded.clone()), || {
        let mut state = EditorState::default();
        let view = EditorView::from(&test_view("one\ntwo\nthree\n", 77));
        state.reconcile(&view, &HashMap::new());
        let text = view.text.materialize();
        let shaped = state.sync_shaped(
            &DocumentText::from(text.as_ref()),
            view.revision,
            Viewport::default(),
            300.0,
        );
        let _ = shaped.visible; // the shaped view stays alive for the span
    });
    let names = recorded.lock().expect("recorder lock").clone();
    assert!(
        names.contains(&"render.scan"),
        "missing render.scan in {names:?}"
    );
    assert!(
        names.contains(&"render.shaping"),
        "missing render.shaping in {names:?}"
    );
}

#[test]
fn pointer_toggle_and_escape_collapse_follow_the_set_vocabulary() {
    // E-14 pointer vocabulary + D-6 Escape collapse, exercised through
    // the same state methods the event path uses.
    let text = "one two three";
    let mut state = EditorWidget::<EditorAction>::state_for_test();
    state.select_click(text, 1, mouse::click::Kind::Single, false, false);
    assert_eq!(state.selection(), (1, 1));
    // Mod-click adds a second caret; the primary stays first (canonical
    // order), and a second toggle on the same spot removes it again.
    assert!(state.selections.toggle_member(text, 5, (5, 5)), "added");
    assert_eq!(state.selections.len(), 2);
    assert!(!state.selections.toggle_member(text, 5, (5, 5)), "removed");
    assert_eq!(state.selections.len(), 1);
    // The last member is never removed by a toggle.
    assert!(!state.selections.toggle_member(text, 1, (1, 1)));
    assert_eq!(state.selections.len(), 1);
    // Escape collapse: a range folds to its head; a caret is a no-op.
    state.select_click(text, 4, mouse::click::Kind::Double, false, false);
    assert_eq!(state.selection(), (4, 7));
    assert!(state.selections.escape_collapse(text));
    assert_eq!(state.selection(), (7, 7));
    assert!(!state.selections.escape_collapse(text));
}

#[test]
fn escape_collapse_drops_additional_members_first() {
    let text = "one two three";
    let mut state = EditorWidget::<EditorAction>::state_for_test();
    state.select_click(text, 0, mouse::click::Kind::Double, false, false);
    assert!(state.selections.toggle_member(text, 8, (8, 8)));
    assert_eq!(state.selections.len(), 2);
    // First Escape: additional members drop, the primary range stays.
    assert!(state.selections.escape_collapse(text));
    assert_eq!(state.selections.len(), 1);
    assert_eq!(state.selection(), (0, 3));
    // Second Escape: the remaining range folds to its head.
    assert!(state.selections.escape_collapse(text));
    assert_eq!(state.selection(), (3, 3));
}

#[test]
fn viewport_slice_maps_offsets_and_the_band_covers_the_viewport() {
    let source = "zero\none\ntwo\nthree\nfour";
    let viewport = Viewport {
        first_line: 2,
        visible_lines: 2,
        ..Viewport::default()
    };
    let (visible, source_start) = slice_lines(source, 2, 2);
    assert_eq!(visible, "two\nthree\n");
    assert_eq!(source_start, "zero\none\n".len());
    assert_eq!(
        hit_test_visible(source, 2, 2, 0.0, 1.0, 300.0),
        source_start
    );
    // The shaped band spans one viewport of margin around the viewport.
    let mut state = EditorState::default();
    let shaped = state.sync_shaped(&DocumentText::from(source), 1, viewport, 300.0);
    assert_eq!(shaped.band_start, 0);
    assert_eq!(shaped.visible, source);
    // A tall document's band is viewport-bounded on both sides.
    let tall = "line\n".repeat(200);
    let deep = Viewport {
        first_line: 100,
        visible_lines: 2,
        ..Viewport::default()
    };
    let band = state.sync_shaped(&DocumentText::from(tall.as_str()), 1, deep, 300.0);
    assert_eq!(band.band_start, 98);
    assert_eq!(band.source_start, 98 * "line\n".len());
    // Each band line is one row here, so the viewport start sits two
    // band rows down.
    assert_eq!(
        band.paint_offset(deep),
        2.0 * TypeMetrics::default().line_height
    );
    // Moving one line keeps the covering band; the paint offset then
    // skips exactly the one band row above the viewport.
    let high = Viewport {
        first_line: 99,
        ..deep
    };
    let band = state.sync_shaped(&DocumentText::from(tall.as_str()), 1, high, 300.0);
    assert_eq!(band.band_start, 98);
    assert_eq!(band.paint_offset(high), TypeMetrics::default().line_height);
}

#[test]
fn pointer_hit_test_places_and_extends_selection_at_glyph_boundary() {
    let text = "abcdef";
    let shaped = shape_text(text, 300.0, TypeMetrics::default());
    let first_run = shaped.layout_runs().next().expect("one shaped line");
    let target = &first_run.glyphs[3];
    let expected_byte = target.start;
    let mut state = EditorState {
        viewport: Viewport {
            visible_lines: 1,
            ..Viewport::default()
        },
        ..EditorState::default()
    };

    state.place_caret_from_point(text, 0, target.x + 0.1, 1.0, 300.0, false);
    assert_eq!(state.selections.caret(), expected_byte);
    assert_eq!(state.selection(), (expected_byte, expected_byte));
    state.place_caret_from_point(text, 0, first_run.glyphs[1].x + 0.1, 1.0, 300.0, true);
    assert_eq!(
        state.selection(),
        (first_run.glyphs[1].start, expected_byte)
    );
}

#[test]
fn widget_state_resets_on_reopen_and_clamps_after_reload() {
    let old = EditorView {
        buffer_id: 1,
        revision: 2,
        text: "long text".into(),
        path: std::path::PathBuf::from("one.md"),
        state: flavite_buffer::state::BufferState::Dirty,
        last_edit: None,
    };
    let mut state = EditorState {
        buffer_id: Some(old.buffer_id),
        ..EditorState::default()
    };
    state.selections.replace_with("long text", &[(8, 4)], 0);

    let shorter_same_buffer = EditorView {
        revision: 3,
        text: "x".into(),
        ..old.clone()
    };
    state.reconcile(&shorter_same_buffer, &HashMap::new());
    assert_eq!(state.selection(), (1, 1));

    let reopened = EditorView {
        buffer_id: 2,
        text: "new".into(),
        ..shorter_same_buffer
    };
    state.focused = true;
    state.reconcile(&reopened, &HashMap::new());
    assert_eq!(state.selections.caret(), 0);
    assert_eq!(state.selection(), (0, 0));
    assert!(!state.focused);
}

#[test]
fn home_and_end_are_line_local() {
    let text = "first\nsecond\nthird";
    assert_eq!(line_bounds(text, 8), (6, 12));
}

#[test]
fn caret_motion_scrolls_the_viewport_to_keep_the_caret_visible() {
    let text = "one\ntwo\nthree\nfour\nfive";
    let mut state = EditorState {
        viewport: Viewport {
            visible_lines: 3,
            ..Viewport::default()
        },
        ..EditorState::default()
    };
    state
        .selections
        .replace_with(text, &[(text.len(), text.len())], 0);
    let doc = DocumentText::from(text);
    state.ensure_caret_visible(&doc);
    assert_eq!(state.viewport.first_line, 2);

    state.selections.replace_with(text, &[(0, 0)], 0);
    state.ensure_caret_visible(&doc);
    assert_eq!(state.viewport.first_line, 0);
}

/// S8-T4 (structure paths at the widget layer): the segment cache's
/// spans (the widget's producer, RFC-0011 S5) equal the bridge path's
/// spans equal the pulldown path's spans on representative docs — the
/// AC-5 parity through the exact producers the widget uses.
#[test]
fn structure_spans_segment_and_bridge_paths_match_pulldown() {
    let docs = [
        "# H [[link]] #tag ^block\n\nBody with ![[embed.png]] and `[[code]]`.\n",
        "- item [[a]]\n- [x] task #t\n\n| [[c]] | d |\n|---|---|\n| e | [[f]] |\n",
        "> quote [[q]]\n\n```\n[[fenced]]\n```\n",
    ];
    for doc in docs {
        // The bridge path (the semantics record).
        let bridge = bridge_structure_spans(doc);
        assert!(!bridge.0.is_empty(), "bridge must yield links: {doc}");
        let parsed = flavite_syntax::pulldown_glue::parse_normalized(doc).unwrap();
        let pulldown = crate::links::spans_from_pulldown(parsed);
        assert_eq!(bridge, pulldown, "bridge must equal pulldown: {doc}");

        // The segment cache (the widget's producer; first sync is a
        // full build).
        let mut segment = flavite_syntax::segment::SegmentIndex::new();
        segment.sync(&doc, None);
        let segment_spans = crate::links::spans_from_canonical(
            segment.spans().0,
            segment.spans().1,
            segment.spans().2,
        );
        assert_eq!(
            segment_spans, pulldown,
            "segment spans must equal pulldown: {doc}"
        );
    }
}

/// S7-T4 / RFC-0011 S5 (plain mode): ≥ 64 MiB documents yield zero
/// spans even when the text is full of links, and the segment cache is
/// never touched (the plain gate precedes structure work); the same
/// content below the threshold yields spans through the segment cache —
/// proving the gate, not the parser, empties the result.
#[test]
fn structure_spans_plain_mode_gates_huge_documents() {
    let mut huge = String::with_capacity(HUGE_TEXT_THRESHOLD + 1024);
    while huge.len() < HUGE_TEXT_THRESHOLD {
        huge.push_str("[[link]] #tag ^block\n");
    }
    assert!(huge.len() >= HUGE_TEXT_THRESHOLD);

    let mut state = EditorState::default();
    let huge_view = EditorView {
        revision: 1,
        text: DocumentText::from(huge.as_str()),
        ..long_view(0)
    };
    state.reconcile(&huge_view, &HashMap::new());
    assert!(state.link_spans.is_empty() && state.decorations.is_empty());
    assert_eq!(
        state.segment.segment_count(),
        0,
        "plain gate must precede any segment work"
    );

    // Same content below the threshold does produce spans — the gate is
    // length, not content. The segment cache is the producer now.
    let small = &huge[..100_000];
    let small_view = EditorView {
        revision: 2,
        text: DocumentText::from(small),
        ..huge_view.clone()
    };
    state.reconcile(&small_view, &HashMap::new());
    assert!(!state.link_spans.is_empty() && !state.decorations.is_empty());
    assert!(state.segment.segment_count() >= 1);
}

/// S5-T5 (D10 carried over): repeated segment-sync failures degrade the
/// cache to plain-for-session — spans cleared, one warning, editing
/// unaffected.
#[test]
fn s5_t5_structure_degradation_clears_spans_and_warns_once() {
    install_permissive_tracing_default();
    struct Recording(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
    impl tracing::subscriber::Subscriber for Recording {
        fn register_callsite(
            &self,
            _metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().level() == &tracing::Level::WARN {
                self.0.lock().expect("recorder lock").push("warn".into());
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
        fn clone_span(&self, _span: &tracing::span::Id) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
    }

    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    tracing::subscriber::with_default(Recording(recorded.clone()), || {
        let base_view = EditorView {
            revision: 1,
            text: "prose [[a]]\n\n```\n[[hidden]]\n```\n".into(),
            ..long_view(0)
        };
        let mut state = EditorState::default();
        state.reconcile(&base_view, &HashMap::new());
        assert!(!state.link_spans.is_empty(), "healthy sync yields spans");
        for step in 0..4u64 {
            state.segment.inject_inconsistent_cache();
            let mut view = base_view.clone();
            view.revision += step + 1;
            view.last_edit = Some(flavite_syntax::EditRange {
                start: 1,
                old_end: 1,
                new_end: 2,
            });
            state.reconcile(&view, &HashMap::new());
        }
        assert!(
            state.segment.is_degraded(),
            "must degrade after repeated failures"
        );
        assert!(
            state.link_spans.is_empty() && state.decorations.is_empty(),
            "degraded session drops spans"
        );
        // Editing/undo stay functional: further reconciles are spanless
        // but never panic.
        let mut later = base_view.clone();
        later.revision = 100;
        state.reconcile(&later, &HashMap::new());
        assert!(state.link_spans.is_empty());
    });
    let warns = recorded.lock().expect("recorder lock").clone();
    assert_eq!(warns.len(), 1, "degradation warning must fire exactly once");
}

/// S4-T1 (NFR-5): the widget performs zero full-document line-window
/// queries on the typing path. The line-index machinery is gone
/// (RFC-0011 S4): no full-document line-window query and no full-text
/// newline scan exist in production code, and a 200-keystroke session
/// keeps the only line vector band-local. The structural guards fail if
/// a reintroduced full-document scan appears.
#[test]
fn s4_t1_typing_session_never_queries_a_full_document_line_window() {
    let source = [
        include_str!("../mod.rs"),
        include_str!("../state.rs"),
        include_str!("../shaping.rs"),
        include_str!("../paint.rs"),
        include_str!("../widget_impl.rs"),
    ]
    .concat();
    // Build the needles without embedding the literal (the test source
    // lives in the file it inspects).
    let line_window = format!("line{}starts_in(", "_");
    let index_scan = format!("match{}indices", "_");
    assert!(
        !source.contains(&line_window),
        "widget sources must not query line windows (full-document line index removed)"
    );
    assert!(
        !source.contains(&index_scan),
        "widget sources must not run newline-index scans"
    );

    // The 200-keystroke session: revision change → reconcile → shaping →
    // paint, exactly the widget's frame order. Band identity stays
    // viewport-bounded (the band vector is the only line vector).
    let base = (0..200u32)
        .map(|index| format!("line {index:03} alpha beta gamma delta\n"))
        .collect::<String>();
    let width = 800.0_f32;
    let line_height = TypeMetrics::default().line_height;
    let viewport = Viewport {
        first_line: 50,
        visible_lines: 15,
        ..Viewport::default()
    };
    let paint_height = 15.0 * line_height;
    let mut text = base.clone();
    let mut state = EditorState::default();
    for frame in 0..200u64 {
        let marker = format!("line {:03}", 50 + (frame as usize % 100));
        let at = text.find(&marker).expect("marker line") + marker.len();
        text.replace_range(at..at + 1, if frame % 2 == 0 { "X" } else { "x" });
        let view = EditorView {
            revision: 2 + frame,
            text: DocumentText::from(text.as_str()),
            ..long_view(0)
        };
        state.reconcile(&view, &HashMap::new());
        let painted = state.painted_line_count_for_perf(
            &view.text,
            view.revision,
            viewport,
            width,
            paint_height,
        );
        assert!(painted > 0, "paint paints lines");
        let shaped = state.sync_shaped(&view.text, view.revision, viewport, width);
        // The band stays viewport-bounded (15 visible lines + margins),
        // never document-sized.
        assert!(
            shaped.line_starts.len() <= 60,
            "band line vector must stay bounded, got {}",
            shaped.line_starts.len()
        );
    }
    assert!(state.revision.is_some());
}

/// S4-T2 (A8): the two-finger decoration walk decides exactly what the
/// reference per-glyph `.find`/`.any` scan decides, on randomized
/// non-overlapping span sets and glyph windows.
#[test]
fn s4_t2_two_finger_decoration_walk_matches_the_reference_scan() {
    fn reference(
        links: &[LinkSpan],
        decos: &[flavite_syntax::ScannedSpan],
        glyphs: &[(usize, usize)],
    ) -> Vec<(Option<LinkResolution>, bool)> {
        glyphs
            .iter()
            .map(|&(gs, ge)| {
                let link = links
                    .iter()
                    .find(|span| span.span.start < ge && span.span.end > gs)
                    .map(|span| span.resolution);
                let deco = decos
                    .iter()
                    .any(|span| span.span.start.0 < ge && span.span.end.0 > gs);
                (link, deco)
            })
            .collect()
    }

    fn link_span(start: usize, end: usize, resolution: LinkResolution) -> LinkSpan {
        LinkSpan {
            span: start..end,
            payload: flavite_syntax::scanner::LinkPayload {
                target_raw: "t".into(),
                alias: None,
                anchor: None,
                by_id: false,
            },
            embed: false,
            resolution,
        }
    }

    fn deco_span(start: usize, end: usize) -> flavite_syntax::ScannedSpan {
        flavite_syntax::ScannedSpan {
            span: flavite_syntax::text::Span::new(
                flavite_syntax::TextByte(start),
                flavite_syntax::TextByte(end),
            ),
            kind: flavite_syntax::scanner::SpanKind::Tag,
            payload: None,
        }
    }

    // Deterministic corpus: overlapping-free, source-ordered spans with
    // gaps, plus a glyph window that starts inside a span and ends
    // inside another.
    let links = [
        link_span(2, 6, LinkResolution::Resolved),
        link_span(10, 14, LinkResolution::MultipleCandidates),
        link_span(20, 30, LinkResolution::Unresolved),
    ];
    let decos = [
        deco_span(0, 3),
        deco_span(8, 9),
        deco_span(25, 27),
        deco_span(40, 45),
    ];
    let glyphs: Vec<(usize, usize)> = (0..50).map(|i| (i, i + 1)).collect();
    assert_eq!(
        per_glyph_decorations(&links, &decos, glyphs.iter().copied()),
        reference(&links, &decos, &glyphs)
    );

    proptest::proptest!(|(spans in prop::collection::vec(
        (0usize..400, 1usize..12, 0usize..3),
        0..12,
    ))| {
        // Sort and de-overlap to build a valid span set.
        let mut sorted = spans;
        sorted.sort_unstable_by_key(|&(s, _, _)| s);
        let mut links = Vec::new();
        let mut decos = Vec::new();
        let mut cursor = 0usize;
        for (start, len, kind) in sorted {
            let start = start.max(cursor);
            let end = start + len;
            if kind == 0 {
                links.push(link_span(start, end, LinkResolution::Unresolved));
            } else {
                decos.push(deco_span(start, end));
            }
            cursor = end;
        }
        let glyphs: Vec<(usize, usize)> = (0..420).step_by(3).map(|i| (i, i + 2)).collect();
        prop_assert_eq!(
            per_glyph_decorations(&links, &decos, glyphs.iter().copied()),
            reference(&links, &decos, &glyphs)
        );
    });
}

/// S4-T3 (AC-6): plain-mode (≥64 MiB) typing does zero structure work
/// and zero full-document materialization; the tree serves band slicing.
#[test]
fn s4_t3_plain_mode_huge_document_zero_structure_zero_scans() {
    let mut huge = String::with_capacity(HUGE_TEXT_THRESHOLD + 4096);
    while huge.len() < HUGE_TEXT_THRESHOLD {
        huge.push_str("[[link]] #tag ^block\n");
    }
    assert!(huge.len() >= HUGE_TEXT_THRESHOLD);

    let viewport = Viewport {
        first_line: 0,
        visible_lines: 3,
        ..Viewport::default()
    };
    let mut state = EditorState::default();
    let mut view = EditorView {
        buffer_id: 1,
        revision: 1,
        text: DocumentText::from(huge.as_str()),
        path: std::path::PathBuf::from("huge.md"),
        state: BufferState::Clean,
        last_edit: None,
    };
    state.reconcile(&view, &HashMap::new());
    // Plain mode: zero structure spans.
    assert!(state.link_spans.is_empty() && state.decorations.is_empty());
    // Zero materialization: the per-revision text cache is untouched.
    assert!(
        state.materialized_text.borrow().is_none(),
        "plain-mode typing must not materialize the document"
    );

    // Band slicing is tree-backed and matches the source slice.
    let shaped = state.sync_shaped(&view.text, view.revision, viewport, 800.0);
    assert_eq!(shaped.band_start, 0);
    assert_eq!(
        shaped.visible,
        &huge[..shaped.visible.len()],
        "band text equals the source slice"
    );

    // Typing/undo stay functional: a few keystrokes reconcile new
    // revisions with zero structure work and zero materialization.
    let mut typed = huge.clone();
    for step in 0..10u64 {
        typed.insert(0, 'x');
        view.revision += 1;
        view.text = DocumentText::from(typed.as_str());
        state.reconcile(&view, &HashMap::new());
        assert!(state.link_spans.is_empty());
        assert!(state.decorations.is_empty());
        assert!(
            state.materialized_text.borrow().is_none(),
            "keystroke {step} must not materialize"
        );
        let _ = state.sync_shaped(&view.text, view.revision, viewport, 800.0);
    }
}
