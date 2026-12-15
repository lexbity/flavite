use super::paint::{
    caret_position, command_preview_rects, keyboard_input_blocked, link_action_at,
    match_preview_rects, paint_members, per_glyph_decorations,
};
use super::shaping::{band_line_content, band_line_spans, painted_line_indices, shape_text};
use super::*;

impl<Message: 'static> Widget<Message, Theme, iced::Renderer> for EditorWidget<'_, Message> {
    fn size(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn layout(&mut self, tree: &mut Tree, _renderer: &iced::Renderer, limits: &Limits) -> Node {
        let size = limits.resolve(self.width, self.height, Size::new(640.0, 480.0));
        let state = tree.state.downcast_mut::<EditorState>();
        state.viewport.set_height(size.height - PAD_Y * 2.0);
        state.text_width = self.text_wrap_width(size.width);
        // RFC-0011 S4: the shaping band is sliced from the tree — layout
        // never materializes the document.
        state.sync_shaped(
            &self.view.text,
            self.view.revision,
            state.viewport,
            self.text_wrap_width(size.width),
        );
        Node::new(size)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<EditorState>();
        let bounds = layout.bounds();
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: Border::default(),
                ..renderer::Quad::default()
            },
            Background::Color(self.colors.background),
        );
        let clip = bounds
            .intersection(viewport)
            .unwrap_or(Rectangle::with_size(Size::ZERO));
        let text_width = self.text_wrap_width(bounds.width);
        // RFC-0011 S4: shaping, line geometry, and paint query the tree; the
        // document is never materialized on the frame path. Interactive
        // overlays (context preview, autocomplete, composition) materialize
        // lazily below.
        let document = &self.view.text;
        // The persistent band covers the viewport plus its margin. When the
        // cache misses at draw time (the viewport moved between layout and
        // draw, or a width/type/revision change bypassed layout), shape
        // locally rather than paint a stale band.
        let local_buffer;
        let local_visible;
        let local_starts;
        let shaped_view: ShapedView<'_> = if let Some(view) =
            state.cached_shaped_view(self.view.revision, state.viewport, text_width)
        {
            view
        } else {
            let (band_start, band_lines) = band_window(state.viewport, document.line_count());
            let (visible, start) = state.slice_lines(document, band_start, band_lines);
            local_starts = shape_line_starts(&visible);
            local_buffer = shape_text(&visible, text_width, self.type_metrics);
            local_visible = visible;
            ShapedView {
                buffer: &local_buffer,
                visible: local_visible.as_str(),
                source_start: start,
                band_start,
                line_starts: &local_starts,
            }
        };
        // RFC-0008 S1 (FR-10): the paint phase (per-frame fill_text + quad
        // geometry). Emission happens on the real render path; the S3
        // headless-renderer double drives it in tests.
        let _paint_span = tracing::info_span!("render.paint").entered();
        let paint_offset = shaped_view.paint_offset(state.viewport);
        // Bound selection work by the physical rows being painted, even
        // when one logical line wraps far below the viewport. Band rows
        // above the viewport start sit at negative paint positions and are
        // culled here.
        let paint_height = (bounds.height - PAD_Y * 2.0).max(0.0);
        let runs: Vec<_> = shaped_view
            .buffer
            .layout_runs()
            .filter(|run| {
                let top = run.line_top - paint_offset;
                top < paint_height && top + self.type_metrics.line_height > 0.0
            })
            .collect();
        let source_start = shaped_view.source_start;
        let visible_text = shaped_view.visible;
        let line_starts = shaped_view.line_starts;
        let visible_end = source_start
            + runs
                .iter()
                .map(|run| {
                    let start = line_starts
                        .get(run.line_i)
                        .copied()
                        .unwrap_or(visible_text.len());
                    let end = run.glyphs.iter().map(|glyph| glyph.end).max().unwrap_or(0);
                    start + end
                })
                .max()
                .unwrap_or(0);
        let paint_text = &visible_text[..visible_end
            .saturating_sub(source_start)
            .min(visible_text.len())];
        let visible_members = paint_members(state.selections.members(), source_start, visible_end);
        // OFF-state muted fill (FEUX-0002 FR-13): a surviving multi-member
        // set renders with the muted channel while Context Mode is off; the
        // standing count in the note chrome is the non-color redundancy.
        let selection_fill = if !self.context_mode.active() && state.selections.len() > 1 {
            self.colors.selection_muted
        } else {
            self.colors.selection
        };
        if !visible_members.is_empty() {
            for run in &runs {
                let line_start = source_start
                    + line_starts
                        .get(run.line_i)
                        .copied()
                        .unwrap_or(visible_text.len());
                for glyph in run.glyphs {
                    let glyph_start = line_start + glyph.start;
                    let glyph_end = line_start + glyph.end;
                    let at = visible_members.partition_point(|member| member.end() <= glyph_start);
                    let hit = visible_members.get(at).is_some_and(|member| {
                        glyph_end > member.start() && glyph_start < member.end()
                    });
                    if hit {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: Rectangle::new(
                                    Point::new(
                                        bounds.x + PAD_X + glyph.x,
                                        bounds.y + PAD_Y + run.line_top - paint_offset,
                                    ),
                                    Size::new(glyph.w.max(1.0), self.type_metrics.line_height),
                                ),
                                border: Border::default(),
                                ..renderer::Quad::default()
                            },
                            Background::Color(selection_fill),
                        );
                    }
                }
            }
        }
        if self.context_mode.active()
            && state.composition.is_none()
            && let Some(command) = self.context_preview
        {
            // The implicit-effect outline generalizes to every member before
            // a destructive invocation (FEUX-0002 X04, E-6). The context
            // preview is a user-paced overlay — materialize on demand, never
            // on the typing path.
            let text = state.materialized_text(&self.view);
            for range in
                flavite_edit_context::effect::implicit_ranges(&text, visible_members, command)
            {
                for rect in command_preview_rects(
                    paint_text,
                    source_start,
                    line_starts,
                    &runs,
                    range,
                    self.type_metrics,
                    paint_offset,
                ) {
                    let rect = Rectangle::new(
                        Point::new(bounds.x + PAD_X + rect.x, bounds.y + PAD_Y + rect.y),
                        rect.size(),
                    );
                    if let Some(rect) = rect.intersection(&clip) {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: rect,
                                border: Border {
                                    color: self.colors.text,
                                    width: 1.5,
                                    ..Border::default()
                                },
                                ..renderer::Quad::default()
                            },
                            Background::Color(Color::TRANSPARENT),
                        );
                    }
                }
            }
        }
        if let Some(spans) = &self.match_preview {
            // Match-selection draft overlay (FEUX-0002 X06/E-11): outline-
            // only, viewport-bounded, never a committed representation.
            for rect in match_preview_rects(
                paint_text,
                source_start,
                line_starts,
                &runs,
                spans,
                self.type_metrics,
                paint_offset,
            ) {
                let rect = Rectangle::new(
                    Point::new(bounds.x + PAD_X + rect.x, bounds.y + PAD_Y + rect.y),
                    rect.size(),
                );
                if let Some(rect) = rect.intersection(&clip) {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: rect,
                            border: Border {
                                color: self.colors.text,
                                width: 1.0,
                                ..Border::default()
                            },
                            ..renderer::Quad::default()
                        },
                        Background::Color(Color::TRANSPARENT),
                    );
                }
            }
        }
        // Use the semantic scanner for link decorations. No markdown parser or
        // second link grammar is embedded in the widget. RFC-0011 S4 (A8):
        // spans intersecting each line are picked by partition-point windows,
        // and glyphs and spans are both source-ordered, so a two-finger walk
        // advances through each line's active spans — O(glyphs + spans) per
        // line instead of O(glyphs × spans). The line end is band-relative
        // (the band always ends on a line boundary), so no full-document
        // `line_bounds` scan runs per line.
        for run in &runs {
            let line_start = source_start
                + line_starts
                    .get(run.line_i)
                    .copied()
                    .unwrap_or(visible_text.len());
            let line_end = source_start
                + line_starts
                    .get(run.line_i + 1)
                    .copied()
                    .unwrap_or(visible_text.len());
            // Scanner spans are source-ordered and non-overlapping. Jump
            // directly to this paragraph instead of scanning every link in
            // the note and allocating two vectors for each painted row.
            let first = state
                .link_spans
                .partition_point(|span| span.span.end <= line_start);
            let last = state
                .link_spans
                .partition_point(|span| span.span.start < line_end);
            let active_links = &state.link_spans[first..last];
            let first = state
                .decorations
                .partition_point(|span| span.span.end.0 <= line_start);
            let last = state
                .decorations
                .partition_point(|span| span.span.start.0 < line_end);
            let active_decorations = &state.decorations[first..last];
            let decisions = per_glyph_decorations(
                active_links,
                active_decorations,
                run.glyphs
                    .iter()
                    .map(|glyph| (line_start + glyph.start, line_start + glyph.end)),
            );
            for (glyph, (link_resolution, other_decoration)) in run.glyphs.iter().zip(decisions) {
                if link_resolution.is_some() || other_decoration {
                    let color = match link_resolution {
                        Some(LinkResolution::Unresolved) => self.colors.link_unresolved,
                        Some(LinkResolution::MultipleCandidates) => self.colors.link_multiple,
                        _ => self.colors.link,
                    };
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: Rectangle::new(
                                Point::new(
                                    bounds.x + PAD_X + glyph.x,
                                    bounds.y + PAD_Y + run.line_top - paint_offset
                                        + self.type_metrics.line_height
                                        - 2.0,
                                ),
                                Size::new(glyph.w.max(1.0), 1.0),
                            ),
                            border: Border::default(),
                            ..renderer::Quad::default()
                        },
                        Background::Color(color),
                    );
                }
            }
        }
        // RFC-0008 S3 (D3): paint one logical line per `fill_text` — iced's
        // paragraph cache is keyed by content+bounds, so unchanged lines are
        // cache hits and only the edited line's paragraph re-allocates; the
        // cache stays bounded by iced's per-frame trim. Whole-line
        // granularity (FR-3): the bottom edge rounds to whole lines.
        let spans = band_line_spans(
            shaped_view.buffer,
            line_starts.len(),
            self.type_metrics.line_height,
        );
        for index in painted_line_indices(&spans, paint_offset, paint_height) {
            let (top, height) = spans[index];
            renderer.fill_text(
                text::Text {
                    content: band_line_content(visible_text, line_starts, index),
                    bounds: Size::new(text_width, height.max(1.0)),
                    size: iced::Pixels(self.type_metrics.font_size),
                    line_height: text::LineHeight::Absolute(iced::Pixels(
                        self.type_metrics.line_height,
                    )),
                    font: iced::Font::MONOSPACE,
                    align_x: text::Alignment::Left,
                    align_y: iced::alignment::Vertical::Top,
                    shaping: text::Shaping::Advanced,
                    wrapping: text::Wrapping::WordOrGlyph,
                },
                Point::new(bounds.x + PAD_X, bounds.y + PAD_Y + top - paint_offset),
                self.colors.text,
                clip,
            );
        }
        // Scrollbar: only when the document overflows the viewport. The
        // wheel and gutter-drag share this geometry. Line count is the tree's
        // O(1) summary (RFC-0011 S4 A9: the byte-scan fallback is gone).
        let total_lines = document.line_count();
        if total_lines > state.viewport.visible_lines.max(1) {
            let (track_y, track_height, thumb_y, thumb_height, _max_first) = scrollbar_geometry(
                bounds.height,
                total_lines,
                state.viewport.visible_lines.max(1),
                state.viewport.first_line,
            );
            let text = self.colors.text;
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle::new(
                        Point::new(
                            bounds.x + bounds.width - SCROLLBAR_GUTTER,
                            bounds.y + track_y,
                        ),
                        Size::new(SCROLLBAR_GUTTER, track_height),
                    ),
                    border: Border::default(),
                    ..renderer::Quad::default()
                },
                Background::Color(Color::from_rgba(text.r, text.g, text.b, 0.06)),
            );
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle::new(
                        Point::new(
                            bounds.x + bounds.width - SCROLLBAR_GUTTER
                                + (SCROLLBAR_GUTTER - SCROLLBAR_WIDTH) / 2.0,
                            bounds.y + thumb_y,
                        ),
                        Size::new(SCROLLBAR_WIDTH, thumb_height),
                    ),
                    border: Border::default(),
                    ..renderer::Quad::default()
                },
                Background::Color(Color::from_rgba(
                    text.r,
                    text.g,
                    text.b,
                    if state.scroll_drag.is_some() {
                        0.75
                    } else {
                        0.45
                    },
                )),
            );
        }
        if let Some(composition) = &state.composition
            && !composition.preedit.is_empty()
            && composition.start >= source_start
            && composition.start <= visible_end
        {
            let local_start = composition.start - source_start;
            let (x, y) =
                caret_position(&runs, visible_text, line_starts, local_start, paint_offset);
            let preedit_layout = shape_text(
                &composition.preedit,
                self.text_wrap_width(bounds.width),
                self.type_metrics,
            );
            let preedit_width = preedit_layout
                .layout_runs()
                .map(|run| run.glyphs.iter().map(|glyph| glyph.w).sum::<f32>())
                .fold(0.0_f32, f32::max);
            renderer.fill_quad(
                renderer::Quad {
                    bounds: Rectangle::new(
                        Point::new(
                            bounds.x + PAD_X + x,
                            bounds.y + PAD_Y + y + self.type_metrics.line_height - 2.0,
                        ),
                        Size::new(preedit_width.max(1.0), 1.5),
                    ),
                    border: Border::default(),
                    ..renderer::Quad::default()
                },
                Background::Color(self.colors.preedit_underline),
            );
            renderer.fill_text(
                text::Text {
                    content: composition.preedit.clone(),
                    bounds: Size::new(
                        (bounds.width - PAD_X * 2.0).max(1.0),
                        self.type_metrics.line_height,
                    ),
                    size: iced::Pixels(self.type_metrics.font_size),
                    line_height: text::LineHeight::Absolute(iced::Pixels(
                        self.type_metrics.line_height,
                    )),
                    font: iced::Font::MONOSPACE,
                    align_x: text::Alignment::Left,
                    align_y: iced::alignment::Vertical::Top,
                    shaping: text::Shaping::Advanced,
                    wrapping: text::Wrapping::None,
                },
                Point::new(bounds.x + PAD_X + x, bounds.y + PAD_Y + y),
                self.colors.preedit_text,
                clip,
            );
        }
        if state.autocomplete_start.is_some() {
            let matches = state.candidate_matches(&self.candidates);
            let has_create = !state.autocomplete_query.trim().is_empty();
            if !matches.is_empty() || has_create {
                let row_count = matches.len() + usize::from(has_create);
                let line = document.line_index_of(state.selections.caret().min(document.len()));
                let popup = Rectangle::new(
                    Point::new(
                        bounds.x + PAD_X,
                        bounds.y
                            + PAD_Y
                            + (line.saturating_sub(state.viewport.first_line) as f32 + 1.0)
                                * self.type_metrics.line_height,
                    ),
                    Size::new(320.0, row_count as f32 * 23.0 + 8.0),
                );
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: popup,
                        border: Border::default(),
                        ..renderer::Quad::default()
                    },
                    Background::Color(self.colors.autocomplete_background),
                );
                for (index, candidate) in matches.iter().enumerate() {
                    let color = if index == state.autocomplete_selected {
                        self.colors.autocomplete_selected
                    } else {
                        self.colors.autocomplete_text
                    };
                    renderer.fill_text(
                        text::Text {
                            content: format!("{}  ·  {}", candidate.title, candidate.target),
                            bounds: Size::new(304.0, 22.0),
                            size: iced::Pixels(14.0),
                            line_height: text::LineHeight::Absolute(iced::Pixels(18.0)),
                            font: iced::Font::MONOSPACE,
                            align_x: text::Alignment::Left,
                            align_y: iced::alignment::Vertical::Center,
                            shaping: text::Shaping::Advanced,
                            wrapping: text::Wrapping::None,
                        },
                        Point::new(popup.x + 8.0, popup.y + 4.0 + index as f32 * 23.0),
                        color,
                        clip,
                    );
                }
                if has_create {
                    let index = matches.len();
                    let color = if index == state.autocomplete_selected {
                        self.colors.autocomplete_selected
                    } else {
                        self.colors.autocomplete_text
                    };
                    renderer.fill_text(
                        text::Text {
                            content: format!("Create note: {}", state.autocomplete_query.trim()),
                            bounds: Size::new(304.0, 22.0),
                            size: iced::Pixels(14.0),
                            line_height: text::LineHeight::Absolute(iced::Pixels(18.0)),
                            font: iced::Font::MONOSPACE,
                            align_x: text::Alignment::Left,
                            align_y: iced::alignment::Vertical::Center,
                            shaping: text::Shaping::Advanced,
                            wrapping: text::Wrapping::None,
                        },
                        Point::new(popup.x + 8.0, popup.y + 4.0 + index as f32 * 23.0),
                        color,
                        clip,
                    );
                }
            }
        }
        if state.focused {
            // Every member's head paints a caret; the primary keeps the
            // delivered Command 4 px rule (X04: primary thick, others
            // standard). Only heads inside the visible window paint.
            let primary = state.selections.primary_id();
            for member in visible_members {
                if member.head() < source_start || member.head() > visible_end {
                    continue;
                }
                let local_caret = member.head().saturating_sub(source_start);
                let (x, y) =
                    caret_position(&runs, visible_text, line_starts, local_caret, paint_offset);
                let width = if member.id() == primary
                    && self.context_mode == flavite_edit_context::ContextMode::Command
                {
                    4.0
                } else {
                    1.5
                };
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle::new(
                            Point::new(bounds.x + PAD_X + x, bounds.y + PAD_Y + y),
                            Size::new(width, self.type_metrics.line_height),
                        ),
                        border: Border::default(),
                        ..renderer::Quad::default()
                    },
                    Background::Color(self.colors.autocomplete_accent),
                );
            }
        }
    }

    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<EditorState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        let mut state = EditorState::default();
        self.synchronize(&mut state);
        iced::advanced::widget::tree::State::new(state)
    }

    fn diff(&self, tree: &mut Tree) {
        self.synchronize(tree.state.downcast_mut::<EditorState>());
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &iced::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        operation.custom(
            None,
            layout.bounds(),
            tree.state.downcast_mut::<EditorState>(),
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &iced::Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<EditorState>();
        // Modal overlays suppress keyboard and IME edit input only; pointer
        // hit-testing, selection, and focus stay live so an open overlay or
        // stale overlay flag never leaves the editor dead to the mouse.
        if keyboard_input_blocked(self.input_enabled, self.keyboard_enabled, event) {
            return;
        }
        // RFC-0011 S4: no eager materialization per event. Tree/band queries
        // serve hit-testing, line geometry, and paint; `&str`-based
        // interaction APIs (word bounds, selection ops, autocomplete)
        // materialize lazily in their own branches — user-paced, never on
        // the typing path.
        let before_interaction = state.interaction_snapshot(Some(&self.view.text));
        if let iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) = event
            && self.input_enabled
            && self.keyboard_enabled
            && state.composition.is_none()
            && self.on_context.is_some()
            && let Some(position) = cursor.position_in(layout.bounds())
        {
            let byte = state.hit_test_cached(
                &self.view.text,
                self.view.revision,
                state.viewport,
                position.x - PAD_X,
                position.y - PAD_Y,
                self.text_wrap_width(layout.bounds().width),
            );
            // D-9 against the whole set (E-14): a press inside any member
            // keeps the set; anything else resolves the word under the
            // pointer (or a plain caret).
            let inside = state
                .selections
                .members()
                .iter()
                .any(|member| member.start() <= byte && byte <= member.end());
            let selection = if inside {
                state.selections.pairs()
            } else {
                let text = state.materialized_text(&self.view);
                let (a, b) = flavite_edit_context::word_bounds(&text, byte);
                vec![(a, b)]
            };
            self.emit_context(
                state,
                crate::context::ContextEvent::EnterAt(selection),
                shell,
            );
            return;
        }
        if let iced::Event::Keyboard(keyboard::Event::KeyPressed { key, repeat, .. }) = event
            && state.focused
            && state.composition.is_none()
            && self.on_context.is_some()
        {
            use crate::context::ContextEvent;
            use flavite_edit_context::ContextCommand;
            if let iced::Event::Keyboard(key_event) = event
                && self
                    .context_toggle
                    .as_ref()
                    .is_some_and(|matches| matches(key_event))
            {
                if !repeat {
                    self.emit_context(state, ContextEvent::Command(ContextCommand::Toggle), shell);
                }
                shell.capture_event();
                return;
            }
            if matches!(key, Key::Named(Named::Escape))
                && state.autocomplete_start.is_none()
                && self.context_mode.active()
            {
                self.emit_context(state, ContextEvent::Command(ContextCommand::Escape), shell);
                return;
            }
        }

        if let iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            physical_key,
            modifiers,
            text,
            repeat,
            ..
        }) = event
            && state.focused
            && state.composition.is_none()
            && let Some(callback) = &self.on_input_intent
        {
            let action = key_action(key, *modifiers, text.as_deref());
            let completion_control = state.autocomplete_start.is_some()
                && matches!(
                    key,
                    Key::Named(Named::Enter | Named::ArrowUp | Named::ArrowDown | Named::Escape)
                );
            let context_printable = self.context_mode.active()
                && !modifiers.control()
                && !modifiers.alt()
                && !modifiers.logo()
                && matches!(key, Key::Character(_));
            if (action != KeyAction::Ignore || context_printable) && !completion_control {
                if !matches!(
                    action,
                    KeyAction::Insert | KeyAction::Backspace | KeyAction::Delete | KeyAction::Paste
                ) {
                    state.close_autocomplete();
                }
                let physical = if let keyboard::key::Physical::Code(code) = physical_key {
                    Some(*code)
                } else {
                    None
                };
                let geometry_action = physical
                    .and_then(crate::context::native_code)
                    .and_then(|code| {
                        // X02: Use inline motion check since widget doesn't have access to keymap
                        // Vertical motions: K=Up, J=Down (bare and shifted per default keymap)
                        match code {
                            flavite_edit_context::KeyCode::KeyK => {
                                Some(flavite_edit_context::Motion::Up)
                            }
                            flavite_edit_context::KeyCode::KeyJ => {
                                Some(flavite_edit_context::Motion::Down)
                            }
                            _ => None,
                        }
                    })
                    .map(crate::context::motion_action)
                    .filter(|a| matches!(a, KeyAction::Up | KeyAction::Down))
                    .unwrap_or(action);
                let vertical = if matches!(
                    geometry_action,
                    KeyAction::Up | KeyAction::Down | KeyAction::PageUp | KeyAction::PageDown
                ) {
                    Some(state.vertical_motion(
                        geometry_action,
                        self.text_wrap_width(layout.bounds().width),
                    ))
                } else {
                    state.selections.clear_preferred_x();
                    None
                };
                // The produced text only; clipboard reads happen at the host
                // clipboard seam (FEUX-0002 X04, T-10).
                let committed = text.clone().unwrap_or_default().to_string();
                self.advance_capture(state);
                state.controlled_pending = true;
                let input = crate::input::CapturedInput {
                    buffer: self.view.buffer_id,
                    observed_revision: self.view.revision,
                    sequence: state.interaction_sequence,
                    action,
                    text: committed,
                    extend: modifiers.shift(),
                    document_boundary: modifiers.command() || modifiers.control(),
                    vertical,
                    preferred_x: state.selections.preferred_x_all(),
                    clipboard_acquired: false,
                };
                if let Some(context) = &self.on_context {
                    shell.publish(context(crate::context::ContextRequest {
                        buffer: self.view.buffer_id,
                        revision: self.view.revision,
                        selection: (state.selections.anchor(), state.selections.caret()),
                        selections: state.selections.pairs(),
                        sequence: state.interaction_sequence,
                        event: crate::context::ContextEvent::Key(crate::context::ContextKey {
                            code: physical.and_then(crate::context::native_code),
                            modifiers: crate::context::native_modifiers(*modifiers),
                            repeat: *repeat,
                            input,
                        }),
                    }));
                } else {
                    shell.publish(callback(input));
                }
                shell.capture_event();
                shell.request_redraw();
                return;
            }
        }
        match event {
            iced::Event::InputMethod(input_event) if state.focused => {
                if self.context_mode == flavite_edit_context::ContextMode::Command {
                    shell.capture_event();
                    return;
                }
                if let input_method::Event::Commit(text) = input_event
                    && !text.is_empty()
                    && self.on_input_intent.is_some()
                    && self.on_context.is_some()
                {
                    state.composition = None;
                    self.advance_capture(state);
                    state.controlled_pending = true;
                    self.emit_context_commit(state, text, shell);
                    return;
                }
                if let Some(action) = state.input_method_event(&self.view, input_event) {
                    self.emit(shell, action);
                }
                shell.capture_event();
                shell.request_redraw();
            }
            iced::Event::Window(iced::window::Event::Unfocused) => {
                state.focused = false;
                state.ime_active = false;
                state.composition = None;
                shell.request_input_method::<&str>(&InputMethod::Disabled);
            }
            iced::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
            }
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(position) = cursor.position_in(layout.bounds()) {
                    let bounds = layout.bounds();
                    let total_lines = self.view.text.line_count();
                    let visible_lines = state.viewport.visible_lines.max(1);
                    if total_lines > visible_lines && position.x >= bounds.width - SCROLLBAR_GUTTER
                    {
                        // A press in the scrollbar gutter grabs the thumb (or
                        // jumps to the pressed position) and never starts a
                        // text selection.
                        let (track_y, track_height, thumb_y, thumb_height, max_first) =
                            scrollbar_geometry(
                                bounds.height,
                                total_lines,
                                visible_lines,
                                state.viewport.first_line,
                            );
                        let local_y = (position.y - track_y).clamp(0.0, track_height);
                        let thumb_top = thumb_y - track_y;
                        if local_y >= thumb_top && local_y <= thumb_top + thumb_height {
                            state.scroll_drag = Some(ScrollDrag {
                                grab_offset: local_y - thumb_top,
                            });
                        } else {
                            let ratio = ((local_y - thumb_height / 2.0)
                                / (track_height - thumb_height).max(1.0))
                            .clamp(0.0, 1.0);
                            state.viewport.first_line = (ratio * max_first as f32).round() as usize;
                            state.scroll_drag = Some(ScrollDrag {
                                grab_offset: thumb_height / 2.0,
                            });
                        }
                        state.focused = true;
                        state.ime_active = true;
                    } else {
                        let width = self.text_wrap_width(layout.bounds().width);
                        let byte = state.hit_test_cached(
                            &self.view.text,
                            self.view.revision,
                            state.viewport,
                            position.x - PAD_X,
                            position.y - PAD_Y,
                            width,
                        );
                        // A click on a link navigates (point-and-click contract);
                        // modifier clicks take the same path.
                        if !self.context_mode.active()
                            && let Some(action) =
                                link_action_at(&self.view, &state.link_spans, byte)
                        {
                            self.emit(shell, action);
                            shell.capture_event();
                            shell.request_redraw();
                            return;
                        }
                        state.focused = true;
                        state.ime_active = true;
                        state.selecting = true;
                        let click =
                            mouse::Click::new(position, mouse::Button::Left, state.last_click);
                        state.last_click = Some(click);
                        let text = state.materialized_text(&self.view);
                        state.select_click(
                            &text,
                            byte,
                            click.kind(),
                            state.modifiers.shift(),
                            state.modifiers.command() || state.modifiers.control(),
                        );
                    }
                    shell.capture_event();
                    shell.request_redraw();
                } else {
                    state.focused = false;
                    state.ime_active = false;
                    state.selecting = false;
                    state.composition = None;
                }
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.scroll_drag.is_some() => {
                if let (Some(position), Some(drag)) =
                    (cursor.position_in(layout.bounds()), state.scroll_drag)
                {
                    let bounds = layout.bounds();
                    let total_lines = self.view.text.line_count();
                    let visible_lines = state.viewport.visible_lines.max(1);
                    if total_lines > visible_lines {
                        let (track_y, track_height, _thumb_y, thumb_height, max_first) =
                            scrollbar_geometry(
                                bounds.height,
                                total_lines,
                                visible_lines,
                                state.viewport.first_line,
                            );
                        let travel = (track_height - thumb_height).max(1.0);
                        let local_y = (position.y - track_y - drag.grab_offset).clamp(0.0, travel);
                        let target = (local_y / travel * max_first as f32).round() as usize;
                        if target != state.viewport.first_line {
                            state.viewport.first_line = target;
                            shell.request_redraw();
                        }
                    }
                }
                shell.capture_event();
            }
            iced::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.selecting => {
                if let Some(position) = cursor.position_in(layout.bounds()) {
                    let byte = state.hit_test_cached(
                        &self.view.text,
                        self.view.revision,
                        state.viewport,
                        position.x - PAD_X,
                        position.y - PAD_Y,
                        self.text_wrap_width(layout.bounds().width),
                    );
                    let text = state.materialized_text(&self.view);
                    state.extend_pointer_selection(&text, byte);
                    shell.capture_event();
                    // The selection highlight must be visible on the next
                    // frame, not only after the host acknowledgement round
                    // trip.
                    shell.request_redraw();
                }
            }
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if state.selecting {
                    shell.capture_event();
                }
                state.selecting = false;
                state.mod_drag = None;
                if state.scroll_drag.take().is_some() {
                    shell.capture_event();
                    shell.request_redraw();
                }
            }
            iced::Event::Mouse(mouse::Event::WheelScrolled { delta })
                if cursor.position_in(layout.bounds()).is_some() =>
            {
                let lines = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / self.type_metrics.line_height,
                };
                let total_lines = self.view.text.line_count();
                let visible_lines = state.viewport.visible_lines.max(1);
                // The viewport stays full: the last page bounds the scroll,
                // matching the scrollbar thumb's travel. Wheel-up arrives as
                // a positive y delta and scrolls toward the document start.
                let max_first = total_lines.saturating_sub(visible_lines.min(total_lines));
                if lines > 0.0 {
                    state.viewport.first_line = state
                        .viewport
                        .first_line
                        .saturating_sub(lines.ceil() as usize);
                } else {
                    state.viewport.first_line = state
                        .viewport
                        .first_line
                        .saturating_add(lines.abs().ceil() as usize)
                        .min(max_first);
                }
                shell.capture_event();
                shell.request_redraw();
            }
            iced::Event::Mouse(mouse::Event::ButtonPressed(_)) => {}
            iced::Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if state.focused && state.composition.is_none() =>
            {
                // Widget-owned interceptions only (X04/X05: one captured-intent
                // path for everything else). The autocomplete popup consumes
                // its navigation keys; plain-edit Escape collapses the set
                // (D-6 via E-14: additional selections first, then a range to
                // its head). Both are selection-local; nothing here types.
                let completion_control = state.autocomplete_start.is_some()
                    && matches!(
                        key,
                        Key::Named(
                            Named::Enter | Named::ArrowUp | Named::ArrowDown | Named::Escape
                        )
                    )
                    && !modifiers.control()
                    && !modifiers.alt()
                    && !modifiers.logo();
                let escape_collapse = matches!(key, Key::Named(Named::Escape))
                    && !completion_control
                    && self.context_mode == flavite_edit_context::ContextMode::Off
                    && !modifiers.control()
                    && !modifiers.alt()
                    && !modifiers.logo()
                    && {
                        let text = state.materialized_text(&self.view);
                        state.selections.escape_collapse(&text)
                    };
                if (completion_control && self.autocomplete_key(state, key, shell))
                    || escape_collapse
                {
                    shell.capture_event();
                    shell.request_redraw();
                }
            }
            _ => {}
        }
        if self.input_enabled
            && state.focused
            && state.ime_active
            && self.context_mode != flavite_edit_context::ContextMode::Command
        {
            let width = self.text_wrap_width(layout.bounds().width);
            let caret_byte = state.selections.caret();
            let viewport = state.viewport;
            let (x, y) = {
                let shaped =
                    state.sync_shaped(&self.view.text, self.view.revision, viewport, width);
                let runs = shaped.buffer.layout_runs().collect::<Vec<_>>();
                let paint_offset = shaped.paint_offset(viewport);
                let caret = caret_byte
                    .saturating_sub(shaped.source_start)
                    .min(shaped.visible.len());
                caret_position(
                    &runs,
                    shaped.visible,
                    shaped.line_starts,
                    caret,
                    paint_offset,
                )
            };
            shell.request_input_method(&InputMethod::Enabled {
                cursor: Rectangle::new(
                    Point::new(layout.bounds().x + PAD_X + x, layout.bounds().y + PAD_Y + y),
                    Size::new(1.0, self.type_metrics.line_height),
                ),
                purpose: input_method::Purpose::Normal,
                // The widget paints preedit inline itself. Sending a runtime
                // preedit as well would draw a second over-the-spot copy.
                preedit: None::<input_method::Preedit<&str>>,
            });
        } else {
            shell.request_input_method::<&str>(&InputMethod::Disabled);
        }
        // Modifier/unsupported key presses do not acknowledge a caret.
        // While captured edits await redraw their snapshot may still have
        // the old revision, which would break the host's ordered input chain.
        let explicit_interaction = matches!(
            event,
            iced::Event::Mouse(
                mouse::Event::ButtonPressed(mouse::Button::Left)
                    | mouse::Event::ButtonReleased(mouse::Button::Left)
                    | mouse::Event::WheelScrolled { .. }
            )
        );
        let publish_due = !state.selecting
            || state
                .last_publish
                .is_none_or(|instant| instant.elapsed() >= INTERACTION_PUBLISH_INTERVAL);
        if let Some(on_interaction) = &self.on_interaction
            && (explicit_interaction
                || state.interaction_snapshot(Some(&self.view.text)) != before_interaction)
            && publish_due
            && let Some(snapshot) = {
                self.advance_capture(state);
                state.interaction_snapshot(Some(&self.view.text))
            }
        {
            state.last_publish = Some(Instant::now());
            shell.publish(on_interaction(snapshot));
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) {
            if cursor
                .position_in(layout.bounds())
                .is_some_and(|position| position.x >= layout.bounds().width - SCROLLBAR_GUTTER)
            {
                mouse::Interaction::Grabbing
            } else {
                mouse::Interaction::Text
            }
        } else {
            mouse::Interaction::default()
        }
    }
}

pub(super) fn autocomplete_count<Message>(
    widget: &EditorWidget<'_, Message>,
    state: &EditorState,
) -> usize {
    state.candidate_matches(&widget.candidates).len()
        + usize::from(!state.autocomplete_query.trim().is_empty())
}

impl<Message> EditorSurface for EditorWidget<'_, Message> {
    fn view(&self) -> &EditorView {
        &self.view
    }
}

impl<'a, Message: 'static> From<EditorWidget<'a, Message>>
    for iced::Element<'a, Message, Theme, iced::Renderer>
{
    fn from(widget: EditorWidget<'a, Message>) -> Self {
        Self::new(widget)
    }
}
