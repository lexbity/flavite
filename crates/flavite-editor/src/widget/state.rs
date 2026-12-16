use super::paint::line_bounds;
use super::shaping::{
    band_covers, bands_disjoint, expected_buffer_line_count, line_fingerprint, line_fingerprints,
    mono_attrs_list, shape_text, split_line_content_and_ending,
};
#[cfg(feature = "test-support")]
use super::shaping::{band_line_content, band_line_spans, painted_line_indices};
use super::*;

impl EditorState {
    pub(super) fn selection_bounds(text: &str, byte: usize, unit: SelectionUnit) -> (usize, usize) {
        use unicode_segmentation::UnicodeSegmentation;
        match unit {
            SelectionUnit::Character => (byte, byte),
            SelectionUnit::Word => {
                // A drag near the end of a large note must not segment all
                // preceding paragraphs on every pointer event.
                let (line_start, line_end) = line_bounds(text, byte);
                if byte == line_end && byte < text.len() {
                    return (byte, byte + 1);
                }
                text[line_start..line_end]
                    .split_word_bound_indices()
                    .find(|(start, word)| {
                        line_start + start <= byte && byte < line_start + start + word.len()
                    })
                    .map_or((byte, byte), |(start, word)| {
                        (line_start + start, line_start + start + word.len())
                    })
            }
            SelectionUnit::Line => {
                let (start, end) = line_bounds(text, byte);
                (start, if end < text.len() { end + 1 } else { end })
            }
        }
    }

    /// The pointer press vocabulary (FEUX-0002 E-14): a plain click replaces
    /// the set with the unit selection; a Mod click toggles a caret at the
    /// position (removal absorbs boundary carets; the last member is never
    /// removed, and a Mod drag then extends the added member into a range);
    /// Shift extends the primary member's head; double/triple select the
    /// word/line (as an added member under Mod).
    pub(super) fn select_click(
        &mut self,
        text: &str,
        byte: usize,
        kind: mouse::click::Kind,
        extend: bool,
        toggle: bool,
    ) {
        self.selections.clear_preferred_x();
        self.close_autocomplete();
        self.selection_unit = match kind {
            mouse::click::Kind::Single => SelectionUnit::Character,
            mouse::click::Kind::Double => SelectionUnit::Word,
            mouse::click::Kind::Triple => SelectionUnit::Line,
        };
        let (start, end) = Self::selection_bounds(text, byte, self.selection_unit);
        if toggle {
            self.selection_unit = SelectionUnit::Character;
            let added = self.selections.toggle_member(text, byte, (start, end));
            // A removal must not start a drag-add; an addition extends.
            self.mod_drag = added.then_some(byte);
            self.selection_origin = (byte, byte);
            return;
        }
        if extend {
            self.move_to(text, byte, true);
            self.selection_unit = SelectionUnit::Character;
            self.selection_origin = (self.selections.anchor(), self.selections.anchor());
            return;
        }
        self.selections.replace_with(text, &[(start, end)], 0);
        self.selection_origin = (start, end);
    }

    pub(super) fn extend_pointer_selection(&mut self, text: &str, byte: usize) {
        let (start, end) = Self::selection_bounds(text, byte, self.selection_unit);
        if let Some(origin) = self.mod_drag {
            // Mod-drag extends the member added at the press into a range.
            let member = if byte < origin {
                (end, origin)
            } else {
                (origin, end)
            };
            self.selections.set_member_at_point(text, origin, member);
            return;
        }
        let (origin_start, origin_end) = self.selection_origin;
        if byte < origin_start {
            self.selections
                .replace_with(text, &[(origin_end, start)], 0);
        } else {
            self.selections
                .replace_with(text, &[(origin_start, end)], 0);
        }
    }

    /// Move the primary member's head (the delivered extend rule), keeping
    /// every other member of the set.
    pub(super) fn move_to(&mut self, text: &str, byte: usize, extend: bool) {
        let anchor = if extend {
            self.selections.anchor()
        } else {
            byte
        };
        if self.selections.len() == 1 {
            self.selections.replace_with(text, &[(anchor, byte)], 0);
        } else {
            self.selections.move_primary_head(text, anchor, byte);
        }
    }

    pub(super) fn vertical_motion(&self, action: KeyAction, width: f32) -> VerticalMotion {
        let page = self.viewport.visible_lines.saturating_sub(2).max(1) as i32;
        let rows = match action {
            KeyAction::Up => -1,
            KeyAction::Down => 1,
            KeyAction::PageUp => -page,
            KeyAction::PageDown => page,
            _ => unreachable!("vertical action"),
        };
        VerticalMotion {
            rows,
            width,
            metrics: self.type_metrics,
        }
    }

    pub(super) fn candidate_matches(
        &self,
        candidates: &Arc<[CompletionCandidate]>,
    ) -> Arc<[CompletionCandidate]> {
        let mut cache = self.autocomplete_matches.borrow_mut();
        if let Some(cached) = cache.as_ref()
            && cached.query == self.autocomplete_query
            && Arc::ptr_eq(&cached.candidates, candidates)
        {
            return cached.matches.clone();
        }
        let matches: Arc<[CompletionCandidate]> =
            match_candidates(candidates, &self.autocomplete_query, 8)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
                .into();
        *cache = Some(CompletionCache {
            candidates: candidates.clone(),
            query: self.autocomplete_query.clone(),
            matches: matches.clone(),
        });
        matches
    }

    /// Caret byte offset (the primary member's head).
    #[must_use]
    pub fn caret(&self) -> usize {
        self.selections.caret()
    }

    /// Current primary selection in normalized TextByte coordinates.
    #[must_use]
    pub fn selection(&self) -> (usize, usize) {
        let member = self.selections.primary();
        (member.start(), member.end())
    }

    /// Whether an IME owns the current input sequence. Hosts use this to
    /// refuse actions that would hide or replace a composing editor.
    #[must_use]
    /// Whether this editor currently owns keyboard focus.
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn is_composing(&self) -> bool {
        self.composition.is_some()
    }

    pub(super) fn interaction_snapshot(
        &self,
        text: Option<&DocumentText>,
    ) -> Option<EditorInteractionSnapshot> {
        let triples = self.selections.set().to_triples();
        let primary_id = self.selections.primary_id().as_raw();
        Some(EditorInteractionSnapshot {
            sequence: self.interaction_sequence,
            buffer_id: self.buffer_id?,
            revision: self.revision?,
            caret: self.selections.caret(),
            selection: self.selection(),
            primary: triples
                .iter()
                .position(|triple| triple[0] == primary_id as usize)
                .unwrap_or(0),
            selections: triples,
            viewport_anchor: text.map_or(0, |text| self.viewport_anchor(text)),
            focused: self.focused,
            composing: self.is_composing(),
        })
    }

    /// Install a host-controlled interaction acknowledgement. Lower or
    /// equal sequences and mismatched buffer/revision are rejected, so a
    /// delayed or stale acknowledgement can never move the caret back.
    /// The document serves line queries (RFC-0011 S4); `text` serves the
    /// `&str` selection APIs (user-paced).
    pub fn restore_interaction(
        &mut self,
        document: &DocumentText,
        text: &str,
        interaction: EditorInteractionSnapshot,
    ) {
        if self.buffer_id != Some(interaction.buffer_id)
            || self.revision != Some(interaction.revision)
            || interaction.sequence <= self.interaction_sequence
        {
            return;
        }
        // Restore the whole acknowledged set (X04) with its primary member
        // (E-4/FR-4); the primary pair stays authoritative for consumers
        // predating multi-member support.
        let members: Vec<(usize, usize)> = if interaction.selections.is_empty() {
            vec![(
                clamp_char_boundary(text, interaction.selection.0),
                clamp_char_boundary(text, interaction.selection.1),
            )]
        } else {
            interaction
                .selections
                .iter()
                .map(|[_, anchor, head]| {
                    (
                        clamp_char_boundary(text, *anchor),
                        clamp_char_boundary(text, *head),
                    )
                })
                .collect()
        };
        self.selections
            .replace_with(text, &members, interaction.primary);
        self.viewport.first_line =
            document.line_index_of(interaction.viewport_anchor.min(document.len()));
        self.focused = interaction.focused;
        self.ime_active = interaction.focused;
        self.interaction_sequence = interaction.sequence;
        // A reparented editor has not measured its viewport yet. Preserve
        // the host's scroll anchor instead of treating the default one-row
        // height as a reason to scroll the caret to the top.
        if self.focused && self.text_width > 0.0 {
            self.ensure_caret_visible(document);
        }
        self.last_ensured_caret = self.selections.caret();
    }

    /// Feed one platform input-method event through the controlled
    /// composition state; preedit stays transient and commits to at most
    /// one revision-guarded edit.
    pub fn input_method_event(
        &mut self,
        view: &EditorView,
        event: &iced::advanced::input_method::Event,
    ) -> Option<EditorAction> {
        match event {
            input_method::Event::Opened => {
                self.ime_active = true;
                None
            }
            input_method::Event::Preedit(preedit, selection) => {
                if preedit.is_empty() {
                    // winit sends an empty preedit immediately before commit.
                    // Keep an existing transaction alive, but an opened IME
                    // with no preedit is not itself active composition and
                    // must not suppress ordinary key input.
                    if let Some(composition) = &mut self.composition {
                        composition.preedit.clear();
                        composition.selection.clone_from(selection);
                    }
                    return None;
                }
                let (start, end) = self.selection();
                let composition = self.composition.get_or_insert_with(|| Composition {
                    start,
                    end,
                    preedit: String::new(),
                    selection: None,
                });
                composition.preedit.clone_from(preedit);
                composition.selection.clone_from(selection);
                None
            }
            input_method::Event::Commit(committed) => {
                let composition = self.composition.take();
                let (start, end) = composition
                    .map(|composition| (composition.start, composition.end))
                    .unwrap_or_else(|| self.selection());
                if committed.is_empty() {
                    return None;
                }
                let after = start + committed.len();
                self.selections.replace_beyond_text(&[(after, after)], 0);
                self.ensure_caret_visible(&view.text);
                Some(EditorAction::replace(view, start, end, committed.clone()))
            }
            input_method::Event::Closed => {
                self.composition = None;
                // `Closed` ends this composition session, not editor focus.
                // Keep requesting an input method while focused so switching
                // back to an IME can open a new composition without requiring
                // an extra click into the editor.
                None
            }
        }
    }

    pub(super) fn open_autocomplete(&mut self, start: usize) {
        self.autocomplete_start = Some(start);
        self.autocomplete_query.clear();
        self.autocomplete_selected = 0;
    }

    pub(super) fn close_autocomplete(&mut self) {
        self.autocomplete_start = None;
        self.autocomplete_query.clear();
        self.autocomplete_selected = 0;
    }

    pub(super) fn refresh_completion(&mut self, text: &str) {
        let Some(start) = self.autocomplete_start else {
            return;
        };
        let query = text
            .get(start..self.selections.caret())
            .and_then(|prefix| prefix.strip_prefix("[["));
        if self.selections.anchor() == self.selections.caret()
            && let Some(query) = query
            && !query.contains(['[', ']', '\n', '\r', '|', '#'])
        {
            self.autocomplete_query = query.into();
        } else {
            self.close_autocomplete();
        }
    }

    /// Reconcile widget state with a replacement controlled buffer view
    /// (reload, journal patch, reopen under the same tab role).
    pub fn reconcile(
        &mut self,
        view: &EditorView,
        link_resolutions: &HashMap<String, LinkResolution>,
    ) {
        self.reconcile_view(view, link_resolutions, true);
    }

    /// Materialized bytes for a view revision, cached per revision
    /// (RFC-0011 S3/S4). One O(n) materialization per revision, populated
    /// lazily: the structure bridge (below the plain gate) and the
    /// user-paced interaction paths (selection/word-bound/autocomplete APIs
    /// that take `&str`) use it; shaping, line geometry, and paint never
    /// do — they query the tree. Repeated calls for the same revision clone
    /// the `Arc` (O(1)).
    pub(super) fn materialized_text(&self, view: &EditorView) -> std::sync::Arc<str> {
        if let Some((revision, text)) = self.materialized_text.borrow().as_ref()
            && *revision == view.revision
        {
            return text.clone();
        }
        let text = view.text.materialize();
        *self.materialized_text.borrow_mut() = Some((view.revision, text.clone()));
        text
    }

    pub(super) fn reconcile_view(
        &mut self,
        view: &EditorView,
        link_resolutions: &HashMap<String, LinkResolution>,
        refresh_resolutions: bool,
    ) {
        if self
            .buffer_id
            .is_some_and(|buffer_id| buffer_id != view.buffer_id)
        {
            *self = Self::default();
        }
        self.buffer_id = Some(view.buffer_id);
        if self.revision != Some(view.revision) {
            // RFC-0008 S1 (FR-10): the structure-parse phase (`render.scan`).
            // RFC-0011 S5: the segment cache replaces the whole-document
            // bridge — the last O(n) keystroke cost is gone. The plain-mode
            // gate runs first (unchanged): ≥ HUGE_TEXT_THRESHOLD documents do
            // zero structure work and zero materialization. Below the gate
            // the cache syncs incrementally (O(segment + tail)) and produces
            // byte-identical spans to the bridge.
            let report = if view.text.len() < HUGE_TEXT_THRESHOLD {
                Some(self.segment.sync(&view.text, view.last_edit))
            } else {
                self.segment_plain_warned = false;
                None
            };
            let _scan_span = tracing::info_span!(
                "render.scan",
                doc_len = view.text.len(),
                segments_rebuilt = report.map_or(0, |r| r.rebuilt_segments)
            )
            .entered();
            if let Some(_report) = report
                && !self.segment.is_degraded()
            {
                let (links, tags, block_ids) = self.segment.spans();
                let (link_spans, decorations) =
                    crate::links::spans_from_canonical(links, tags, block_ids);
                self.link_spans = link_spans;
                self.decorations = decorations;
            } else {
                // Plain mode or degraded: zero spans for the session.
                self.link_spans.clear();
                self.decorations.clear();
            }
            // D10: warn once when the structure cache degrades to plain mode
            // (spans dropped for the session). Rendering never blocks on
            // structure — this is observability, not an error path.
            if self.segment.is_degraded() && !self.segment_plain_warned {
                tracing::warn!(
                    buffer_id = view.buffer_id,
                    revision = view.revision,
                    "structure cache degraded to plain mode after repeated sync failures (RFC-0011 S5 D10); spans dropped for the session"
                );
                self.segment_plain_warned = true;
            }
            self.revision = Some(view.revision);
        }
        if refresh_resolutions && (!link_resolutions.is_empty() || self.resolutions_present) {
            for span in &mut self.link_spans {
                let key = flavite_syntax::text::fold_key(&span.payload.target_raw);
                span.resolution = resolve_link(span, link_resolutions.get(&key).copied());
            }
        }
        self.resolutions_present = !link_resolutions.is_empty();
        self.selections.clamp_document(&view.text);
        self.viewport.line_height = self.type_metrics.line_height;
        self.viewport.first_line = self
            .viewport
            .first_line
            .min(view.text.line_count().saturating_sub(1));
        // Only re-anchor the viewport when the caret moved. Running this
        // every frame would snap the view back to the caret and cancel any
        // wheel or scrollbar scroll away from it.
        if self.selections.caret() != self.last_ensured_caret {
            self.ensure_caret_visible(&view.text);
            self.last_ensured_caret = self.selections.caret();
        }
    }

    /// Keep the caret's line inside the viewport via tree line queries
    /// (O(log n) — no full-document scan). RFC-0011 S4.
    pub(super) fn ensure_caret_visible(&mut self, document: &DocumentText) {
        let caret = self.selections.caret().min(document.len());
        let line = document.line_index_of(caret);
        if line < self.viewport.first_line {
            self.viewport.first_line = line;
        } else if line
            >= self
                .viewport
                .first_line
                .saturating_add(self.viewport.visible_lines.max(1))
        {
            self.viewport.first_line = line + 1 - self.viewport.visible_lines.max(1);
        }
    }

    /// Slice `lines` logical lines starting at `first` via tree line queries
    /// (O(log n + band)). RFC-0011 S4: the per-revision full-document line
    /// index is gone; band geometry is derived from the tree on demand.
    pub(super) fn slice_lines(
        &self,
        document: &DocumentText,
        first: usize,
        lines: usize,
    ) -> (String, usize) {
        let line_count = document.line_count();
        let start_line = first.min(line_count.saturating_sub(1));
        let start = document.line_start_of(start_line);
        let end_line = start_line.saturating_add(lines.max(1)).min(line_count);
        let end = if end_line == line_count {
            document.len()
        } else {
            document.line_start_of(end_line)
        };
        (document.slice(start..end), start)
    }

    /// Byte offset of logical line `first_line` in the source (O(log n)).
    pub(super) fn viewport_anchor(&self, document: &DocumentText) -> usize {
        let line = self
            .viewport
            .first_line
            .min(document.line_count().saturating_sub(1));
        document.line_start_of(line)
    }

    /// Pointer selection against shaped text: places or extends the
    /// selection at the glyph boundary under the point. Takes `&str` (a
    /// test/convenience seam — no interactive path calls it); the hit test
    /// runs against a tree built from the text, the selection moves use the
    /// contiguous text directly.
    pub fn place_caret_from_point(
        &mut self,
        text: &str,
        revision: u64,
        x: f32,
        y: f32,
        width: f32,
        extend: bool,
    ) {
        self.selections.clear_preferred_x();
        let document = DocumentText::from(text);
        let byte = self.hit_test_cached(&document, revision, self.viewport, x, y, width);
        self.move_to(text, byte, extend);
    }

    /// Byte ranges of logical lines `[first, first + lines)` via tree line
    /// queries (O(lines × log n)). RFC-0011 S4.
    pub(super) fn band_line_ranges(
        &self,
        document: &DocumentText,
        first: usize,
        lines: usize,
    ) -> Vec<(usize, usize)> {
        let line_count = document.line_count();
        let first = first.min(line_count.saturating_sub(1));
        let last = (first + lines).min(line_count);
        (first..last)
            .map(|index| {
                let start = document.line_start_of(index);
                let end = if index + 1 < line_count {
                    document.line_start_of(index + 1)
                } else {
                    document.len()
                };
                (start, end)
            })
            .collect()
    }

    /// The cached band's structural invariants (D10 self-heal gate): hashes,
    /// line starts, and buffer line count must all agree with the band.
    pub(super) fn shaping_structurally_consistent(cache: &ShapingCacheV2) -> bool {
        let expected = expected_buffer_line_count(&cache.band.visible);
        cache.line_hashes.len() == expected
            && cache.line_starts.len() == expected
            && cache.buffer.lines.len() == expected
    }

    /// Full rebuild (fresh `Buffer`, discard per-line state): the D10
    /// self-heal / FR-2 fallback. Width/type/band-identity changes and
    /// structural inconsistencies land here.
    pub(super) fn rebuild_shaping(
        &mut self,
        document: &DocumentText,
        revision: u64,
        target: (usize, usize),
        width: f32,
    ) {
        let (band_start, band_lines) = target;
        let (visible, source_start) = self.slice_lines(document, band_start, band_lines);
        let line_starts = shape_line_starts(&visible);
        let line_hashes = line_fingerprints(&visible, &line_starts);
        let buffer = shape_text(&visible, width, self.type_metrics);
        debug_assert_eq!(
            buffer.lines.len(),
            expected_buffer_line_count(&visible),
            "fresh band buffer line count"
        );
        #[cfg(test)]
        let buffer_lines = buffer.lines.len();
        self.shaping = Some(ShapingCacheV2 {
            buffer,
            band: BandState {
                band_start,
                band_lines,
                source_start,
                revision,
                visible,
            },
            width_bits: width.to_bits(),
            type_bits: shaping_type_bits(self.type_metrics),
            line_hashes,
            line_starts,
            #[cfg(test)]
            stats: SpliceStats {
                constructed: buffer_lines,
                removed: 0,
            },
        });
    }

    /// Splice the persistent buffer to match `band` (D2/D10): diff the band's
    /// desired `BufferLine` list against the current lines, replace/insert/
    /// remove only what changed, then one `shape_until_scroll`.
    pub(super) fn splice_shaping(
        &mut self,
        document: &DocumentText,
        revision: u64,
        band: (usize, usize),
    ) {
        let (band_start, band_lines) = band;
        let ranges = self.band_line_ranges(document, band_start, band_lines);

        // Cosmic-text's trailing-empty-line rule: an extra `BufferLine` exists
        // when the band text ends with a line ending (or the band is empty).
        let want_trailing_empty = ranges.last().is_some_and(|&(start, end)| {
            split_line_content_and_ending(&document.slice(start..end)).1
                != cosmic_text::LineEnding::None
        });
        let wanted_lines = ranges.len() + usize::from(want_trailing_empty);

        #[cfg(test)]
        let mut constructed = 0usize;
        #[cfg(test)]
        let mut removed = 0usize;
        let reshaped;
        {
            let cache = self.shaping.as_mut().expect("shaping cache present");
            let attrs = mono_attrs_list();
            let lines = &mut cache.buffer.lines;
            reshaped = {
                let mut reshaped = Vec::new();
                for (index, &(start, end)) in ranges.iter().enumerate() {
                    let piece = document.slice(start..end);
                    let (content, ending) = split_line_content_and_ending(&piece);
                    match lines.get_mut(index) {
                        Some(line) if line.text() != content => {
                            // Reuse the line allocation; marks shape/layout unused so
                            // the targeted reshape below re-shapes exactly this line.
                            line.reset_new(
                                content.to_owned(),
                                ending,
                                attrs.clone(),
                                Shaping::Advanced,
                            );
                            reshaped.push(index);
                            #[cfg(test)]
                            {
                                constructed += 1;
                            }
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
                if lines.len() < wanted_lines {
                    let start = lines.len();
                    reshaped.extend(start..wanted_lines);
                    lines.extend((start..wanted_lines).map(|index| {
                        if let Some(&(range_start, range_end)) = ranges.get(index) {
                            let piece = document.slice(range_start..range_end);
                            let (content, ending) = split_line_content_and_ending(&piece);
                            BufferLine::new(
                                content.to_owned(),
                                ending,
                                attrs.clone(),
                                Shaping::Advanced,
                            )
                        } else {
                            // The trailing empty `BufferLine`.
                            BufferLine::new(
                                String::new(),
                                cosmic_text::LineEnding::None,
                                attrs.clone(),
                                Shaping::Advanced,
                            )
                        }
                    }));
                    #[cfg(test)]
                    {
                        constructed += lines.len() - start;
                    }
                } else if lines.len() > wanted_lines {
                    #[cfg(test)]
                    {
                        removed = lines.len() - wanted_lines;
                    }
                    lines.truncate(wanted_lines);
                }
                reshaped
            };
            // Hashes align with every `BufferLine` (logical lines + the
            // trailing empty line), parallel to `line_starts` and
            // `buffer.lines` (structural invariant in D10). RFC-0011 S4
            // (A9-class): only the changed/entering lines' hashes are
            // recomputed — untouched lines keep theirs (the diff loop above
            // guarantees a line's content equals the source line when it is
            // not in `reshaped`), so a keystroke costs O(changed), not
            // O(band).
            {
                let hashes = &mut cache.line_hashes;
                if hashes.len() < wanted_lines {
                    hashes.resize(wanted_lines, (0, 0));
                }
                for &index in &reshaped {
                    let hash = match ranges.get(index) {
                        Some(&(start, end)) => line_fingerprint(&document.slice(start..end)),
                        None => line_fingerprint(""),
                    };
                    hashes[index] = hash;
                }
                hashes.truncate(wanted_lines);
            }
        }

        let visible: String = ranges
            .iter()
            .map(|&(start, end)| document.slice(start..end))
            .collect();
        let line_starts = shape_line_starts(&visible);
        let cache = self.shaping.as_mut().expect("shaping cache present");
        cache.band.visible = visible;
        cache.line_starts = line_starts;
        cache.band.source_start = ranges.first().map_or(0, |&(start, _)| start);
        cache.band.band_start = band_start;
        cache.band.band_lines = band_lines;
        cache.band.revision = revision;
        #[cfg(test)]
        {
            cache.stats = SpliceStats {
                constructed,
                removed,
            };
        }

        // RFC-0008 S2: shape ONLY the changed/entering lines (the persistent
        // buffer's untouched lines keep their cached layout — D2). This is
        // the keystroke splice cost: O(changed lines), not O(band). The
        // parameters mirror `shape_text`'s `set_size`/`set_wrap` path
        // (WordOrGlyph, no mono width, tab 8).
        FONT_SYSTEM.with(|font_system| {
            let mut font_system = font_system.borrow_mut();
            let cache = self.shaping.as_mut().expect("shaping cache present");
            let metrics = cache.buffer.metrics();
            let width = f32::from_bits(cache.width_bits);
            for &index in &reshaped {
                if let Some(line) = cache.buffer.lines.get_mut(index) {
                    line.layout(
                        &mut font_system,
                        metrics.font_size,
                        Some(width),
                        cosmic_text::Wrap::WordOrGlyph,
                        None,
                        8,
                    );
                }
            }
        });
    }

    /// Read-only cache view for `draw` (no mutation allowed there): the
    /// persistent band when it still covers the viewport and agrees with the
    /// current revision/width/type and its own structural invariants.
    pub(super) fn cached_shaped_view(
        &self,
        revision: u64,
        viewport: Viewport,
        width: f32,
    ) -> Option<ShapedView<'_>> {
        let cache = self.shaping.as_ref()?;
        if cache.width_bits != width.to_bits()
            || cache.type_bits != shaping_type_bits(self.type_metrics)
            || cache.band.revision != revision
            || !band_covers(cache.band.band_start, cache.band.band_lines, viewport)
            || !Self::shaping_structurally_consistent(cache)
        {
            return None;
        }
        Some(ShapedView {
            buffer: &cache.buffer,
            visible: cache.band.visible.as_str(),
            source_start: cache.band.source_start,
            band_start: cache.band.band_start,
            line_starts: &cache.line_starts,
        })
    }

    /// Sync the persistent shaping band to the current (document, revision,
    /// viewport, width) (RFC-0008 S2, RFC-0011 S4). A keystroke splices
    /// only the changed lines; scrolling splices band ends; full rebuilds
    /// happen only per FR-2/D10. Band text is sliced from the tree — no
    /// full-document materialization.
    pub(super) fn sync_shaped(
        &mut self,
        document: &DocumentText,
        revision: u64,
        viewport: Viewport,
        width: f32,
    ) -> ShapedView<'_> {
        let line_count = document.line_count();
        let target = band_window(viewport, line_count);
        // RFC-0008 S1 (FR-10): the shaping phase. Plain integer fields.
        let _shaping_span = tracing::info_span!(
            "render.shaping",
            band_start = target.0,
            band_lines = target.1
        )
        .entered();

        enum Step {
            Rebuild,
            Splice,
            Fresh,
        }
        let covered = self.shaping.as_ref().is_some_and(|cache| {
            band_covers(cache.band.band_start, cache.band.band_lines, viewport)
        });
        let step = match self.shaping.as_ref() {
            None => Step::Rebuild,
            Some(cache) => {
                let invalid_geometry = cache.width_bits != width.to_bits()
                    || cache.type_bits != shaping_type_bits(self.type_metrics)
                    || !Self::shaping_structurally_consistent(cache);
                let band_must_move = !covered;
                let move_is_disjoint = band_must_move
                    && bands_disjoint(cache.band.band_start, cache.band.band_lines, target);
                if invalid_geometry || move_is_disjoint {
                    Step::Rebuild
                } else if band_must_move || cache.band.revision != revision {
                    Step::Splice
                } else {
                    Step::Fresh
                }
            }
        };

        match step {
            Step::Rebuild => self.rebuild_shaping(document, revision, target, width),
            Step::Splice => {
                let band = if covered {
                    let cache = self.shaping.as_ref().expect("shaping cache present");
                    (cache.band.band_start, cache.band.band_lines)
                } else {
                    target
                };
                self.splice_shaping(document, revision, band);
            }
            Step::Fresh => {}
        }

        let cache = self
            .shaping
            .as_ref()
            .expect("shaping cache was just populated");
        ShapedView {
            buffer: &cache.buffer,
            visible: cache.band.visible.as_str(),
            source_start: cache.band.source_start,
            band_start: cache.band.band_start,
            line_starts: &cache.line_starts,
        }
    }

    /// RFC-0008 S2-T4 harness: run one sync (rebuild or splice) headlessly.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn sync_shaped_for_perf(
        &mut self,
        document: &DocumentText,
        revision: u64,
        viewport: Viewport,
        width: f32,
    ) {
        let _ = self.sync_shaped(document, revision, viewport, width);
    }

    /// RFC-0008 S3-T5 harness: run the paint-collection path (spans +
    /// painted-line set + per-line content) headlessly and return the painted
    /// line count (all the work `draw` does before `fill_text`).
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn painted_line_count_for_perf(
        &mut self,
        document: &DocumentText,
        revision: u64,
        viewport: Viewport,
        width: f32,
        paint_height: f32,
    ) -> usize {
        let line_height = self.type_metrics.line_height;
        let shaped = self.sync_shaped(document, revision, viewport, width);
        let spans = band_line_spans(shaped.buffer, shaped.line_starts.len(), line_height);
        let painted = painted_line_indices(&spans, shaped.paint_offset(viewport), paint_height);
        let mut count = 0usize;
        for index in painted {
            let _ = band_line_content(shaped.visible, shaped.line_starts, index);
            count += 1;
        }
        count
    }

    /// Hit-test against the cached band shaping. The point is viewport-local;
    /// the band's rows above the viewport are added back before the hit.
    pub(super) fn hit_test_cached(
        &mut self,
        document: &DocumentText,
        revision: u64,
        viewport: Viewport,
        x: f32,
        y: f32,
        width: f32,
    ) -> usize {
        let view = self.sync_shaped(document, revision, viewport, width);
        let Some(cursor) = view
            .buffer
            .hit(x.max(0.0), y.max(0.0) + view.paint_offset(viewport))
        else {
            return view.source_start + view.visible.len();
        };
        let line_start = view.line_offset(cursor.line);
        view.source_start
            + flavite_syntax::text::clamp_grapheme_boundary(view.visible, line_start + cursor.index)
                .min(view.visible.len())
    }
}
