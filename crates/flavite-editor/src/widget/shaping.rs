use super::*;

/// Documents at or above this size skip markdown structure parsing entirely
/// (plain mode: no spans; RFC-0008 FR-9). Flag-independent; also the gate
/// the paged-buffer RFC inherits.
pub(crate) const HUGE_TEXT_THRESHOLD: usize = 64 * 1024 * 1024;

/// The pulldown bridge: the whole-document structure reference (RFC-0008
/// Appendix C), retained as the parity oracle and the test/bench seam. The
/// widget's typing path does not use it anymore — RFC-0011 S5 routes
/// through the segment cache ([`EditorState::segment`]); the bridge remains
/// the semantics record the segment cache is verified against.
pub(super) fn bridge_structure_spans(
    text: &str,
) -> (Vec<LinkSpan>, Vec<flavite_syntax::ScannedSpan>) {
    let Ok(parsed) = flavite_syntax::pulldown_glue::parse_normalized(text) else {
        return (Vec::new(), Vec::new());
    };
    crate::links::spans_from_pulldown(parsed)
}

/// Test seam for the S8-T5 bench: the bridge path, measured directly and
/// deterministically.
#[doc(hidden)]
#[must_use]
pub fn bridge_structure_spans_for_perf(
    text: &str,
) -> (Vec<LinkSpan>, Vec<flavite_syntax::ScannedSpan>) {
    bridge_structure_spans(text)
}

/// The monospace attribute list every band line is shaped with (matches
/// [`shape_text`]).
pub(super) fn mono_attrs_list() -> cosmic_text::AttrsList {
    cosmic_text::AttrsList::new(&Attrs::new().family(cosmic_text::Family::Monospace))
}

/// Split one whole logical line slice into its content (terminator stripped)
/// and its line ending — mirroring `cosmic_text::LineIter`, which stores the
/// terminator separately from the `BufferLine` text.
pub(super) fn split_line_content_and_ending(slice: &str) -> (&str, cosmic_text::LineEnding) {
    if let Some(content) = slice.strip_suffix("\r\n") {
        (content, cosmic_text::LineEnding::CrLf)
    } else if let Some(content) = slice.strip_suffix("\n\r") {
        (content, cosmic_text::LineEnding::LfCr)
    } else if let Some(content) = slice.strip_suffix('\n') {
        (content, cosmic_text::LineEnding::Lf)
    } else if let Some(content) = slice.strip_suffix('\r') {
        (content, cosmic_text::LineEnding::Cr)
    } else {
        (slice, cosmic_text::LineEnding::None)
    }
}

/// Per-band-line shape spans: `(first-row top, wrapped height)` for every
/// logical line (RFC-0008 S3). Lines without shaped runs (empty/trailing)
/// fall back to one row of `fallback_height`.
pub(super) fn band_line_spans(
    buffer: &ShapingBuffer,
    line_count: usize,
    fallback_height: f32,
) -> Vec<(f32, f32)> {
    let mut tops = vec![f32::NAN; line_count];
    let mut bottoms = vec![0.0_f32; line_count];
    for run in buffer.layout_runs() {
        let index = run.line_i;
        if index < line_count {
            if tops[index].is_nan() {
                tops[index] = run.line_top;
            }
            let bottom = run.line_top + run.line_height;
            if bottom > bottoms[index] {
                bottoms[index] = bottom;
            }
        }
    }
    let mut cursor = 0.0_f32;
    let mut spans = Vec::with_capacity(line_count);
    for index in 0..line_count {
        if !tops[index].is_nan() {
            cursor = tops[index];
        }
        let bottom = if bottoms[index] > 0.0 {
            bottoms[index]
        } else {
            cursor + fallback_height
        };
        spans.push((cursor, (bottom - cursor).max(fallback_height)));
    }
    spans
}

/// Indices of logical band lines intersecting the paint window `[0,
/// paint_height)` (viewport coordinates; FR-3 whole-line granularity).
pub(super) fn painted_line_indices(
    spans: &[(f32, f32)],
    paint_offset: f32,
    paint_height: f32,
) -> Vec<usize> {
    spans
        .iter()
        .enumerate()
        .filter(|&(_, &(top, height))| {
            let top_viewport = top - paint_offset;
            top_viewport < paint_height && top_viewport + height > 0.0
        })
        .map(|(index, _)| index)
        .collect()
}

/// One band line's paint content: the line text WITHOUT its terminator (a
/// trailing newline inside a paragraph would add a blank row).
pub(super) fn band_line_content(visible: &str, starts: &[usize], index: usize) -> String {
    let start = starts
        .get(index)
        .copied()
        .unwrap_or(visible.len())
        .min(visible.len());
    let end = starts
        .get(index + 1)
        .copied()
        .unwrap_or(visible.len())
        .min(visible.len());
    let (content, _) = split_line_content_and_ending(&visible[start..end]);
    content.to_owned()
}

/// The `buffer.lines` length `Buffer::set_text` produces for band text
/// `visible` (mirrors cosmic-text's `LineIter` + trailing-empty-line rule).
pub(super) fn expected_buffer_line_count(visible: &str) -> usize {
    let mut items = 0usize;
    let mut last_has_ending = false;
    for (_, ending) in cosmic_text::LineIter::new(visible) {
        items += 1;
        last_has_ending = ending != cosmic_text::LineEnding::None;
    }
    if items == 0 {
        1
    } else {
        items + usize::from(last_has_ending)
    }
}

/// One 64-bit line fingerprint (D1): byte length + `DefaultHasher` over the
/// line bytes.
pub(super) fn line_fingerprint(slice: &str) -> (usize, u64) {
    (slice.len(), hash_bytes(slice.as_bytes()))
}

/// `DefaultHasher` over bytes (D1 ground-truth hashing).
pub(super) fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Fingerprints for every logical line of `visible` (line boundaries from
/// `starts`).
pub(super) fn line_fingerprints(visible: &str, starts: &[usize]) -> Vec<(usize, u64)> {
    starts
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let end = starts.get(index + 1).copied().unwrap_or(visible.len());
            line_fingerprint(&visible[start..end])
        })
        .collect()
}

/// Whether a band covers a viewport (the cached band is reused while it does).
pub(super) fn band_covers(band_start: usize, band_lines: usize, viewport: Viewport) -> bool {
    let viewport_end = viewport
        .first_line
        .saturating_add(viewport.visible_lines.max(1));
    band_start <= viewport.first_line && viewport_end <= band_start.saturating_add(band_lines)
}

/// Whether two bands share no overlap (touching edges are contiguous and can
/// be spliced).
pub(super) fn bands_disjoint(a_start: usize, a_lines: usize, b: (usize, usize)) -> bool {
    let a_end = a_start.saturating_add(a_lines);
    b.0 >= a_end || a_start >= b.0.saturating_add(b.1)
}

/// Shape text at a fixed monospace width for headless pointer-selection
/// tests and glyph-boundary assertions.
#[doc(hidden)]
#[must_use]
pub fn shape_for_test(text: &str, width: f32) -> ShapingBuffer {
    shape_text(text, width, TypeMetrics::default())
}

pub(crate) fn shape_text(text: &str, width: f32, metrics: TypeMetrics) -> ShapingBuffer {
    FONT_SYSTEM.with(|font_system| {
        let mut font_system = font_system.borrow_mut();
        let mut buffer = ShapingBuffer::new(
            &mut font_system,
            Metrics::new(metrics.font_size, metrics.line_height),
        );
        buffer.set_size(&mut font_system, Some(width), None);
        buffer.set_wrap(&mut font_system, cosmic_text::Wrap::WordOrGlyph);
        buffer.set_text(
            &mut font_system,
            text,
            &Attrs::new().family(cosmic_text::Family::Monospace),
            Shaping::Advanced,
            None,
        );
        buffer.shape_until_scroll(&mut font_system, true);
        buffer
    })
}
