use super::*;

/// Per-glyph link/decoration decisions for one shaped run (RFC-0011 S4
/// A8). `active_links`/`active_decorations` are the run's line window,
/// source-ordered and non-overlapping; glyphs arrive in source order. A
/// two-finger walk advances through each span list as glyphs pass span
/// ends — O(glyphs + spans), replacing the per-glyph `.find`/`.any` scans.
pub(super) fn per_glyph_decorations(
    active_links: &[LinkSpan],
    active_decorations: &[flavite_syntax::ScannedSpan],
    glyphs: impl Iterator<Item = (usize, usize)>,
) -> Vec<(Option<LinkResolution>, bool)> {
    let mut out = Vec::new();
    let mut link_pos = 0usize;
    let mut decoration_pos = 0usize;
    for (glyph_start, glyph_end) in glyphs {
        while link_pos < active_links.len() && active_links[link_pos].span.end <= glyph_start {
            link_pos += 1;
        }
        let link_resolution = active_links
            .get(link_pos)
            .filter(|span| span.span.start < glyph_end)
            .map(|span| span.resolution);
        while decoration_pos < active_decorations.len()
            && active_decorations[decoration_pos].span.end.0 <= glyph_start
        {
            decoration_pos += 1;
        }
        let other_decoration = active_decorations
            .get(decoration_pos)
            .is_some_and(|span| span.span.start.0 < glyph_end);
        out.push((link_resolution, other_decoration));
    }
    out
}

pub(super) fn link_action_at(
    view: &EditorView,
    spans: &[LinkSpan],
    byte: usize,
) -> Option<EditorAction> {
    let link = spans
        .iter()
        .find(|span| !span.embed && span.span.start <= byte && byte < span.span.end)?;
    Some(EditorAction::open_link(
        view,
        LinkNavigation {
            target: link.payload.target_raw.clone(),
            alias: link.payload.alias.clone(),
            anchor: link.payload.anchor.clone(),
            by_id: link.payload.by_id,
            span: flavite_syntax::text::Span::new(
                flavite_syntax::TextByte(link.span.start),
                flavite_syntax::TextByte(link.span.end),
            ),
            create_if_unresolved: true,
        },
    ))
}

/// Whether this event is edit-capable keyboard/IME input that the current
/// gating flags suppress. Both flags gate only keyboard and IME events;
/// pointer events are never blocked, so an open overlay (or a stale overlay
/// flag) can never leave the editor dead to mouse selection.
pub(super) fn keyboard_input_blocked(
    input_enabled: bool,
    keyboard_enabled: bool,
    event: &iced::Event,
) -> bool {
    matches!(
        event,
        iced::Event::Keyboard(keyboard::Event::KeyPressed { .. }) | iced::Event::InputMethod(_)
    ) && (!input_enabled || !keyboard_enabled)
}

/// Shape and hit-test a logical-line slice.
/// Test-only reference implementation; the widget path goes through the
/// cached shaping in [`EditorState::shaped`].
#[cfg(test)]
pub(super) fn hit_test_visible(
    text: &str,
    first_line: usize,
    lines: usize,
    x: f32,
    y: f32,
    width: f32,
) -> usize {
    let (visible, source_start) = slice_lines(text, first_line, lines);
    let buffer = shape_text(&visible, width, TypeMetrics::default());
    let Some(cursor) = buffer.hit(x.max(0.0), y.max(0.0)) else {
        return source_start + visible.len();
    };
    let line_start = line_start_byte(&visible, cursor.line);
    source_start + clamp_char_boundary(&visible, line_start + cursor.index).min(visible.len())
}

/// Slice `lines` logical lines starting at `first` (byte-scan reference;
/// the widget path uses tree queries in [`EditorState::slice_lines`]).
#[cfg(test)]
pub(super) fn slice_lines(text: &str, first: usize, lines: usize) -> (String, usize) {
    let line_count = logical_line_count(text);
    let start_line = first.min(line_count.saturating_sub(1));
    let start = line_start_byte(text, start_line);
    let end_line = start_line.saturating_add(lines.max(1)).min(line_count);
    let end = if end_line == line_count {
        text.len()
    } else {
        line_start_byte(text, end_line)
    };
    (text[start..end].to_owned(), start)
}

#[cfg(test)]
pub(super) fn logical_line_count(text: &str) -> usize {
    text.split('\n').count().max(1)
}

pub(super) fn line_bounds(text: &str, byte: usize) -> (usize, usize) {
    let byte = clamp_char_boundary(text, byte);
    let start = text[..byte].rfind('\n').map_or(0, |newline| newline + 1);
    let end = text[byte..]
        .find('\n')
        .map_or(text.len(), |newline| byte + newline);
    (start, end)
}

#[cfg(test)]
pub(super) fn line_start_byte(text: &str, line: usize) -> usize {
    text.split_inclusive('\n').take(line).map(str::len).sum()
}

/// Geometry is derived from the exact shaped glyph clusters used for text.
/// Joining only visually adjacent rectangles avoids boxing unrelated text in
/// mixed-direction rows. Only the shaped viewport is inspected.
pub(super) fn command_preview_rects(
    visible: &str,
    source_start: usize,
    line_starts: &[usize],
    runs: &[cosmic_text::LayoutRun<'_>],
    range: std::ops::Range<usize>,
    metrics: TypeMetrics,
    paint_offset: f32,
) -> Vec<Rectangle> {
    let mut result = Vec::new();
    for run in runs {
        let line_start = source_start
            + line_starts
                .get(run.line_i)
                .copied()
                .unwrap_or(visible.len());
        let mut spans: Vec<_> = run
            .glyphs
            .iter()
            .filter(|glyph| {
                line_start + glyph.end > range.start && line_start + glyph.start < range.end
            })
            .map(|glyph| (glyph.x, glyph.x + glyph.w.max(1.0)))
            .collect();
        spans.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut merged: Option<(f32, f32)> = None;
        for (left, right) in spans {
            if let Some((_, end)) = &mut merged
                && left <= *end + 0.5
            {
                *end = end.max(right);
            } else {
                if let Some((start, end)) = merged {
                    result.push(Rectangle::new(
                        Point::new(start, run.line_top - paint_offset),
                        Size::new(end - start, metrics.line_height),
                    ));
                }
                merged = Some((left, right));
            }
        }
        if let Some((start, end)) = merged {
            result.push(Rectangle::new(
                Point::new(start, run.line_top - paint_offset),
                Size::new(end - start, metrics.line_height),
            ));
        }
    }
    // Newlines have no glyph. An outlined cell makes an empty-line Cut visible
    // and distinguishes copying/cutting a line with its terminator from Delete.
    for (local, ch) in visible.char_indices() {
        if ch == '\n' && range.contains(&(source_start + local)) {
            let (x, y) = caret_position(runs, visible, line_starts, local, paint_offset);
            result.push(Rectangle::new(
                Point::new(x, y),
                Size::new(metrics.font_size * 0.6, metrics.line_height),
            ));
        }
    }
    result
}

/// Outline rects for a match-selection draft overlay (FEUX-0002 E-11).
/// `spans` must be sorted ascending; only spans intersecting the visible
/// source window cost work (partition-point per run, then per-glyph tests),
/// so paint scales with the viewport, never with N.
pub(super) fn match_preview_rects(
    visible: &str,
    source_start: usize,
    line_starts: &[usize],
    runs: &[cosmic_text::LayoutRun<'_>],
    spans: &[(usize, usize)],
    metrics: TypeMetrics,
    paint_offset: f32,
) -> Vec<Rectangle> {
    let mut result = Vec::new();
    for run in runs {
        let line_start = source_start
            + line_starts
                .get(run.line_i)
                .copied()
                .unwrap_or(visible.len());
        let line_end = line_start + run.text.len();
        let first = spans.partition_point(|&(_, end)| end <= line_start);
        let last = spans.partition_point(|&(start, _)| start < line_end);
        let active = &spans[first..last];
        if active.is_empty() {
            continue;
        }
        let mut covered: Vec<(f32, f32)> = Vec::new();
        for glyph in run.glyphs {
            let glyph_start = line_start + glyph.start;
            let glyph_end = line_start + glyph.end;
            if active
                .iter()
                .any(|&(start, end)| glyph_end > start && glyph_start < end)
            {
                covered.push((glyph.x, glyph.x + glyph.w.max(1.0)));
            }
        }
        if covered.is_empty() {
            continue;
        }
        covered.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut merged: Option<(f32, f32)> = None;
        for (left, right) in covered {
            if let Some((_, end)) = &mut merged
                && left <= *end + 0.5
            {
                *end = end.max(right);
            } else {
                if let Some((start, end)) = merged {
                    result.push(Rectangle::new(
                        Point::new(start, run.line_top),
                        Size::new(end - start, metrics.line_height),
                    ));
                }
                merged = Some((left, right));
            }
        }
        if let Some((start, end)) = merged {
            result.push(Rectangle::new(
                Point::new(start, run.line_top - paint_offset),
                Size::new(end - start, metrics.line_height),
            ));
        }
    }
    // Newlines have no glyph; a covered newline still gets a visible cell.
    for (local, ch) in visible.char_indices() {
        if ch == '\n' {
            let absolute = source_start + local;
            if spans
                .iter()
                .any(|&(start, end)| absolute >= start && absolute < end)
            {
                let (x, y) = caret_position(runs, visible, line_starts, local, paint_offset);
                result.push(Rectangle::new(
                    Point::new(x, y),
                    Size::new(metrics.font_size * 0.6, metrics.line_height),
                ));
            }
        }
    }
    result
}

/// The canonical intervals have monotonically ordered starts and ends.
/// Two binary searches select the paint window without cloning or scanning
/// offscreen members. Boundary carets are included for caret painting.
pub(super) fn paint_members(
    members: &[flavite_buffer::selection::Selection],
    start: usize,
    end: usize,
) -> &[flavite_buffer::selection::Selection] {
    let first = members.partition_point(|member| member.end() < start);
    let last = members.partition_point(|member| member.start() <= end);
    &members[first..last]
}

pub(crate) fn caret_position(
    runs: &[cosmic_text::LayoutRun<'_>],
    text: &str,
    line_starts: &[usize],
    byte: usize,
    paint_offset: f32,
) -> (f32, f32) {
    for (index, run) in runs.iter().enumerate() {
        let line_start = line_starts.get(run.line_i).copied().unwrap_or(text.len());
        let line_end = line_start + run.text.len();
        if byte < line_start || byte > line_end {
            continue;
        }
        // `run.text` covers the entire source paragraph, including rows
        // after this one. A caret on a wrapped row must skip earlier rows.
        if runs.get(index + 1).is_some_and(|next| {
            next.line_i == run.line_i
                && next
                    .glyphs
                    .iter()
                    .map(|glyph| glyph.start)
                    .min()
                    .is_some_and(|start| byte >= line_start + start)
        }) {
            continue;
        }
        for glyph in run.glyphs {
            let glyph_start = line_start + glyph.start;
            let glyph_end = line_start + glyph.end;
            if byte <= glyph_start {
                return (glyph.x, run.line_top - paint_offset);
            }
            if byte < glyph_end {
                return (glyph.x, run.line_top - paint_offset);
            }
        }
        if byte <= line_end {
            let x = run.glyphs.last().map_or(0.0, |glyph| glyph.x + glyph.w);
            return (x, run.line_top - paint_offset);
        }
    }
    (
        0.0,
        runs.last().map_or(0.0, |run| run.line_top) - paint_offset,
    )
}
