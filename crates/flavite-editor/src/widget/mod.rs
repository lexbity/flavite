//! Custom iced editor widget over a revisioned, immutable API view.

use flavite_api::CompletionCandidate;

use crate::keymap::{KeyAction, key_action};
use crate::links::{LinkResolution, LinkSpan, match_candidates, resolve_link};
use crate::navigation::VerticalMotion;
use crate::selections::EditorSelections;
use crate::surface::{EditorAction, EditorSurface, EditorView, LinkNavigation};
use crate::viewport::{Viewport, clamp_char_boundary};
use cosmic_text::{Attrs, Buffer as ShapingBuffer, BufferLine, FontSystem, Metrics, Shaping};
#[cfg(feature = "test-support")]
use flavite_api::BufferView;
use flavite_buffer::chunks::DocumentText;
use iced::advanced::input_method::InputMethod;
use iced::advanced::{
    Clipboard, Layout, Renderer as AdvancedRenderer, Shell, Widget, input_method,
    layout::{Limits, Node},
    mouse, renderer, text,
    text::Renderer as TextRenderer,
    widget::Tree,
};
use iced::keyboard::{self, Key, Modifiers, key::Named};
use iced::{Background, Border, Color, Length, Point, Rectangle, Size, Theme};
use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};

const FONT_SIZE: f32 = 16.0;
const LINE_HEIGHT: f32 = 22.0;
const PAD_X: f32 = 12.0;

/// The host's own wrap-width computation for layout-dependent commands
/// (`editor.add_caret_above/below` row targets, X05): identical to the
/// widget's wrap width so both sides agree on visual rows.
#[must_use]
pub fn wrap_width_for(bounds_width: f32, max_line_width: Option<f32>) -> f32 {
    let available = (bounds_width - PAD_X * 2.0).max(1.0);
    match max_line_width {
        Some(max) => available.min(max.max(1.0)),
        None => available,
    }
}
const PAD_Y: f32 = 10.0;
/// Scrollbar thumb width in logical pixels.
const SCROLLBAR_WIDTH: f32 = 8.0;
/// Hit-test gutter at the pane's right edge (thumb + click slop).
const SCROLLBAR_GUTTER: f32 = 16.0;

/// Scrollbar geometry for a pane of `height`: track top, track height,
/// thumb top, thumb height, and the maximum `first_line` (the viewport
/// stays full — the last page bounds the scroll).
fn scrollbar_geometry(
    height: f32,
    total_lines: usize,
    visible_lines: usize,
    first_line: usize,
) -> (f32, f32, f32, f32, usize) {
    let track_y = PAD_Y;
    let track_height = (height - PAD_Y * 2.0).max(1.0);
    let shown = visible_lines.min(total_lines).max(1);
    let max_first = total_lines.saturating_sub(shown);
    let thumb_height = (track_height * shown as f32 / total_lines.max(1) as f32)
        .max(24.0)
        .min(track_height);
    let travel = (track_height - thumb_height).max(1.0);
    let thumb_y = track_y + travel * (first_line.min(max_first) as f32 / max_first.max(1) as f32);
    (track_y, track_height, thumb_y, thumb_height, max_first)
}

/// The editor's type settings: font size in logical pixels and the derived
/// line height. The host sets these from its interface preferences (W11);
/// the default reproduces the historical fixed metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypeMetrics {
    /// Font size in logical pixels.
    pub font_size: f32,
    /// Line height in logical pixels; caret, scroll, and glyph math all
    /// derive from this single value.
    pub line_height: f32,
}

impl Default for TypeMetrics {
    fn default() -> Self {
        Self {
            font_size: FONT_SIZE,
            line_height: LINE_HEIGHT,
        }
    }
}

impl TypeMetrics {
    /// Metrics for a font size with the standard 1.4 line ratio, rounded
    /// to the nearest half pixel so positions stay stable.
    #[must_use]
    pub fn for_font_size(font_size: f32) -> Self {
        Self {
            font_size,
            line_height: (font_size * 1.4 * 2.0).round() / 2.0,
        }
    }
}

/// Host-provided semantic colors for editor chrome (W11): selection,
/// link families, text, preedit, and autocomplete. The host derives these
/// from its active scheme; the defaults reproduce the historical palette
/// so headless callers keep the previous rendering.
#[derive(Debug, Clone, Copy)]
pub struct EditorColors {
    /// Selection highlight fill.
    pub selection: Color,
    /// Muted selection fill for a surviving multi-member set while Context
    /// Mode is Off (FEUX-0002 FR-13): derived from the same semantic token
    /// with a lower alpha, never a new palette entry.
    pub selection_muted: Color,
    /// Editor surface fill (xpi themes: the package's field color; the
    /// built-in palettes keep the shell background).
    pub background: Color,
    /// Resolved link underline.
    pub link: Color,
    /// Unresolved link underline.
    pub link_unresolved: Color,
    /// Ambiguous link underline.
    pub link_multiple: Color,
    /// Editor text fill.
    pub text: Color,
    /// Composition preedit underline.
    pub preedit_underline: Color,
    /// Composition preedit text.
    pub preedit_text: Color,
    /// Autocomplete popup background.
    pub autocomplete_background: Color,
    /// Autocomplete selected row.
    pub autocomplete_selected: Color,
    /// Autocomplete unselected row.
    pub autocomplete_text: Color,
    /// Autocomplete create-row accent.
    pub autocomplete_accent: Color,
}

impl Default for EditorColors {
    fn default() -> Self {
        Self {
            background: Color::from_rgb(0.098, 0.114, 0.137),
            selection: Color::from_rgba(0.24, 0.42, 0.67, 0.55),
            selection_muted: Color::from_rgba(0.24, 0.42, 0.67, 0.22),
            link: Color::from_rgb(0.35, 0.67, 0.98),
            link_unresolved: Color::from_rgb(0.95, 0.48, 0.43),
            link_multiple: Color::from_rgb(0.96, 0.73, 0.32),
            text: Color::from_rgb(0.88, 0.90, 0.93),
            preedit_underline: Color::from_rgb(0.98, 0.78, 0.35),
            preedit_text: Color::from_rgb(1.0, 0.86, 0.55),
            autocomplete_background: Color::from_rgb(0.15, 0.17, 0.20),
            autocomplete_selected: Color::from_rgb(0.55, 0.78, 1.0),
            autocomplete_text: Color::from_rgb(0.82, 0.84, 0.87),
            autocomplete_accent: Color::from_rgb(0.45, 0.72, 1.0),
        }
    }
}

/// Interaction snapshots are published immediately on press/release/scroll;
/// during a drag they are coalesced to at most one per frame so a pointer
/// sweep cannot flood the host acknowledgement loop.
const INTERACTION_PUBLISH_INTERVAL: Duration = Duration::from_millis(16);

thread_local! {
    static FONT_SYSTEM: RefCell<FontSystem> = RefCell::new(FontSystem::new());
}

/// Custom editor surface. Mutations are emitted as revision-guarded actions;
/// this widget never mutates a buffer or accesses the filesystem itself.
type ContextToggle<'a> = Box<dyn Fn(&keyboard::Event) -> bool + 'a>;

pub struct EditorWidget<'a, Message> {
    context_mode: flavite_edit_context::ContextMode,
    context_preview: Option<flavite_edit_context::ContextCommand>,
    /// Match-selection draft overlay (FEUX-0002 X06/E-11): outline-only,
    /// never a committed representation.
    match_preview: Option<Arc<[(usize, usize)]>>,
    on_context: Option<Box<dyn Fn(crate::context::ContextRequest) -> Message + 'a>>,
    context_toggle: Option<ContextToggle<'a>>,
    view: EditorView,
    candidates: Arc<[CompletionCandidate]>,
    link_resolutions: Arc<HashMap<String, LinkResolution>>,
    stable_links: bool,
    on_action: Box<dyn Fn(EditorAction) -> Message + 'a>,
    on_interaction: Option<Box<dyn Fn(EditorInteractionSnapshot) -> Message + 'a>>,
    initial_interaction: Option<EditorInteractionSnapshot>,
    view_key: Option<(u128, u64)>,
    capture_sequence: Option<Arc<std::sync::atomic::AtomicU64>>,
    input_enabled: bool,
    keyboard_enabled: bool,
    on_input_intent: Option<Box<dyn Fn(crate::input::CapturedInput) -> Message + 'a>>,
    width: Length,
    height: Length,
    /// Host-configured type settings (W11 editor font size).
    type_metrics: TypeMetrics,
    /// Optional readable-line-width cap in logical pixels (`None` = the
    /// full pane width minus padding). Text wraps inside this width and
    /// stays left-aligned; it is a wrap constraint, not a reflow anchor.
    max_line_width: Option<f32>,
    /// Host-provided semantic chrome colors (W11).
    colors: EditorColors,
    _message: PhantomData<Message>,
}

impl<'a, Message> EditorWidget<'a, Message> {
    /// Create an editor from the API's immutable revisioned view. Production
    /// shells share an already-owned revision through [`Self::from_view`];
    /// this copy-making constructor exists for deterministic tests.
    #[cfg(feature = "test-support")]
    pub fn new(view: &BufferView, on_action: impl Fn(EditorAction) -> Message + 'a) -> Self {
        Self::from_view(EditorView::from(view), on_action)
    }

    /// Create an editor from an already shared, API-owned text revision.
    pub fn from_view(view: EditorView, on_action: impl Fn(EditorAction) -> Message + 'a) -> Self {
        Self {
            context_mode: flavite_edit_context::ContextMode::Off,
            context_preview: None,
            match_preview: None,
            on_context: None,
            context_toggle: None,
            view,
            candidates: Arc::from([]),
            link_resolutions: Arc::new(HashMap::new()),
            stable_links: false,
            on_action: Box::new(on_action),
            on_interaction: None,
            initial_interaction: None,
            view_key: None,
            capture_sequence: None,
            input_enabled: true,
            keyboard_enabled: true,
            on_input_intent: None,
            width: Length::Fill,
            height: Length::Fill,
            type_metrics: TypeMetrics::default(),
            max_line_width: None,
            colors: EditorColors::default(),
            _message: PhantomData,
        }
    }

    /// Use the lease-owned sequence across remounted widgets of this view.
    #[must_use]
    pub fn with_capture_sequence(mut self, sequence: Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.capture_sequence = Some(sequence);
        self
    }

    fn advance_capture(&self, state: &mut EditorState) {
        let floor = state
            .interaction_sequence
            .max(self.initial_interaction.as_ref().map_or(0, |s| s.sequence));
        state.interaction_sequence = self.capture_sequence.as_ref().map_or_else(
            || floor.saturating_add(1),
            |sequence| {
                use std::sync::atomic::Ordering;
                sequence
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                        Some(old.max(floor).saturating_add(1))
                    })
                    .unwrap()
                    .max(floor)
                    .saturating_add(1)
            },
        );
    }

    /// Set the semantic chrome colors from the host's active scheme (W11).
    #[must_use]
    pub fn with_colors(mut self, colors: EditorColors) -> Self {
        self.colors = colors;
        self
    }

    /// Interpret command-state physical keys without inserting source text.
    #[must_use]
    pub fn with_context_mode(
        mut self,
        mode: flavite_edit_context::ContextMode,
        on_context: impl Fn(crate::context::ContextRequest) -> Message + 'a,
    ) -> Self {
        self.context_mode = mode;
        self.on_context = Some(Box::new(on_context));
        self
    }

    /// Paint a prospective implicit range without changing editor state.
    #[must_use]
    pub fn with_command_preview(
        mut self,
        command: Option<flavite_edit_context::ContextCommand>,
    ) -> Self {
        self.context_preview = command;
        self
    }

    /// Paint a match-selection draft overlay (FEUX-0002 E-11): outline-only
    /// spans that never mutate the committed set. `None` clears it.
    #[must_use]
    pub fn with_match_preview(mut self, spans: Option<Arc<[(usize, usize)]>>) -> Self {
        self.match_preview = spans;
        self
    }

    fn emit_context(
        &self,
        state: &mut EditorState,
        event: crate::context::ContextEvent,
        shell: &mut Shell<'_, Message>,
    ) {
        if let Some(callback) = &self.on_context {
            self.advance_capture(state);
            shell.publish(callback(crate::context::ContextRequest {
                buffer: self.view.buffer_id,
                revision: self.view.revision,
                selection: (state.selections.anchor(), state.selections.caret()),
                selections: state.selections.pairs(),
                sequence: state.interaction_sequence,
                event,
            }));
            shell.capture_event();
            shell.request_redraw();
        }
    }

    fn emit_context_commit(&self, state: &EditorState, text: &str, shell: &mut Shell<'_, Message>) {
        if let Some(callback) = &self.on_context {
            shell.publish(callback(crate::context::ContextRequest {
                buffer: self.view.buffer_id,
                revision: self.view.revision,
                selection: (state.selections.anchor(), state.selections.caret()),
                selections: state.selections.pairs(),
                sequence: state.interaction_sequence,
                event: crate::context::ContextEvent::Commit(crate::input::CapturedInput {
                    buffer: self.view.buffer_id,
                    observed_revision: self.view.revision,
                    sequence: state.interaction_sequence,
                    action: KeyAction::Insert,
                    text: text.into(),
                    extend: false,
                    document_boundary: false,
                    vertical: None,
                    preferred_x: Vec::new(),
                    clipboard_acquired: false,
                }),
            }));
            shell.capture_event();
            shell.request_redraw();
        }
    }

    /// Let the host's resolved keybinding catalogue own the toggle chord.
    #[must_use]
    pub fn with_context_toggle(mut self, matches: impl Fn(&keyboard::Event) -> bool + 'a) -> Self {
        self.context_toggle = Some(Box::new(matches));
        self
    }

    /// Set the editor type settings from the host's preferences (W11).
    #[must_use]
    pub fn with_type_metrics(mut self, metrics: TypeMetrics) -> Self {
        self.type_metrics = metrics;
        self
    }

    /// Cap the wrap width (readable line width, W11). `None` restores the
    /// full pane width.
    #[must_use]
    pub fn with_max_line_width(mut self, max_line_width: Option<f32>) -> Self {
        self.max_line_width = max_line_width;
        self
    }

    /// The wrap width for a pane of `bounds.width`: the readable-line
    /// preference caps the text column; the pane width bounds it below.
    #[must_use]
    pub(crate) fn text_wrap_width(&self, bounds_width: f32) -> f32 {
        wrap_width_for(bounds_width, self.max_line_width)
    }

    /// Supply an indexed title/alias snapshot for in-memory autocomplete.
    #[must_use]
    pub fn with_candidates(mut self, candidates: Arc<[CompletionCandidate]>) -> Self {
        self.candidates = candidates;
        self
    }

    /// Supply resolver verdicts keyed by the folded raw link target. Verdicts
    /// come from the index snapshot API; the editor does not rank candidates.
    #[must_use]
    pub fn with_link_resolutions(
        mut self,
        resolutions: Arc<HashMap<String, LinkResolution>>,
    ) -> Self {
        self.link_resolutions = resolutions;
        self
    }

    /// Opt in to inserting stable-ID link syntax when a candidate has an
    /// unconflicted stable ID. Defaults to ordinary readable wikilinks.
    #[must_use]
    pub fn with_stable_links(mut self, enabled: bool) -> Self {
        self.stable_links = enabled;
        self
    }

    /// Publish acknowledged focus, caret, selection, and composition changes
    /// to the host without copying document text into widget state.
    #[must_use]
    pub fn with_interaction(
        mut self,
        on_interaction: impl Fn(EditorInteractionSnapshot) -> Message + 'a,
    ) -> Self {
        self.on_interaction = Some(Box::new(on_interaction));
        self
    }

    /// Restore host-acknowledged input state after a widget runtime is
    /// recreated or reparented.
    #[must_use]
    pub fn with_initial_interaction(mut self, interaction: EditorInteractionSnapshot) -> Self {
        self.initial_interaction = Some(interaction);
        self
    }

    /// Stable host identity prevents a retained widget slot from inheriting
    /// another view's caret when two views share a buffer.
    #[must_use]
    pub fn with_view_key(mut self, key: u128, incarnation: u64) -> Self {
        self.view_key = Some((key, incarnation));
        self
    }

    /// Modal overlays suppress background editor input without losing its caret.
    #[must_use]
    pub fn with_input_enabled(mut self, enabled: bool) -> Self {
        self.input_enabled = enabled;
        self
    }

    /// Set the requested widget width.
    #[must_use]
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Keep pointer focus available while another control owns keyboard input.
    #[must_use]
    pub fn with_keyboard_enabled(mut self, enabled: bool) -> Self {
        self.keyboard_enabled = enabled;
        self
    }

    /// Capture ordered physical input for an acknowledged host controller.
    /// Existing standalone adapters can retain the guarded edit callback.
    #[must_use]
    pub fn with_input_intents(
        mut self,
        callback: impl Fn(crate::input::CapturedInput) -> Message + 'a,
    ) -> Self {
        self.on_input_intent = Some(Box::new(callback));
        self
    }

    /// Set the requested widget height.
    #[must_use]
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    /// Build a headless state for embedding and deterministic tests.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn state_for_test() -> EditorState {
        EditorState::default()
    }

    fn emit(&self, shell: &mut Shell<'_, Message>, action: EditorAction) {
        shell.publish((self.on_action)(action));
    }

    fn synchronize(&self, state: &mut EditorState) {
        if state.view_key != self.view_key
            || state.buffer_id.is_some_and(|id| id != self.view.buffer_id)
        {
            *state = EditorState::default();
            state.view_key = self.view_key;
        }
        if state.type_metrics != self.type_metrics {
            state.type_metrics = self.type_metrics;
            state.viewport.line_height = self.type_metrics.line_height;
            state.shaping = None;
            state.selections.clear_preferred_x();
        }
        // Resolver verdicts are immutable snapshots. Reuse them on focus and
        // selection redraws; a new source revision always reapplies verdicts.
        let same_resolutions = state
            .resolution_snapshot
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, &self.link_resolutions));
        let source_changed = state.revision != Some(self.view.revision);
        let refresh = !same_resolutions || source_changed;
        state.reconcile_view(&self.view, &self.link_resolutions, refresh);
        state.resolution_snapshot = Some(self.link_resolutions.clone());
        if self.context_mode == flavite_edit_context::ContextMode::Command {
            state.close_autocomplete();
            state.composition = None;
        }
        if let Some(interaction) = self.initial_interaction.clone() {
            if source_changed && !state.controlled_pending && interaction.sequence > 0 {
                // Pointer release/blur events can have a larger local sequence
                // while still naming the old text. A new acknowledged source
                // revision owns its selection and focus. Keep the native
                // capture counter monotonic after installing that receipt.
                let captured_sequence = state.interaction_sequence;
                state.interaction_sequence = interaction.sequence - 1;
                let text = state.materialized_text(&self.view);
                state.restore_interaction(&self.view.text, &text, interaction);
                state.interaction_sequence = state.interaction_sequence.max(captured_sequence);
            } else if self.on_input_intent.is_some()
                && state.controlled_pending
                && interaction.sequence > state.controlled_ack
            {
                let captured_sequence = state.interaction_sequence;
                let incoming_sequence = interaction.sequence;
                state.interaction_sequence = incoming_sequence.saturating_sub(1);
                let text = state.materialized_text(&self.view);
                state.restore_interaction(&self.view.text, &text, interaction);
                state.interaction_sequence = state.interaction_sequence.max(captured_sequence);
                state.controlled_ack = incoming_sequence;
                state.controlled_pending = incoming_sequence < captured_sequence;
                if text
                    .get(..state.selections.caret())
                    .is_some_and(|text| text.ends_with("[["))
                {
                    state.open_autocomplete(state.selections.caret() - 2);
                }
            } else {
                let text = state.materialized_text(&self.view);
                state.restore_interaction(&self.view.text, &text, interaction);
            }
        }
        // RFC-0011 S4: the completion refresh materializes only when the
        // popup is actually open (a user-paced overlay), never on the plain
        // typing path.
        if state.autocomplete_start.is_some() {
            let text = state.materialized_text(&self.view);
            state.refresh_completion(&text);
        }
    }

    /// The widget-owned autocomplete interception (the single captured-intent
    /// contract leaves no other keyboard interpretation here: every other key
    /// publishes a [`crate::input::CapturedInput`] for the host to interpret).
    /// Returns whether the key was consumed by the popup.
    fn autocomplete_key(
        &self,
        state: &mut EditorState,
        key: &Key,
        shell: &mut Shell<'_, Message>,
    ) -> bool {
        if state.autocomplete_start.is_none() {
            return false;
        }
        match key {
            Key::Named(Named::Escape) => {
                state.close_autocomplete();
                true
            }
            Key::Named(Named::ArrowUp) => {
                state.autocomplete_selected = state.autocomplete_selected.saturating_sub(1);
                true
            }
            Key::Named(Named::ArrowDown) => {
                let count = autocomplete_count(self, state);
                state.autocomplete_selected = state
                    .autocomplete_selected
                    .saturating_add(1)
                    .min(count.saturating_sub(1));
                true
            }
            Key::Named(Named::Enter) => {
                let matches = state.candidate_matches(&self.candidates);
                if let Some(candidate) = matches.get(state.autocomplete_selected) {
                    let start = state.autocomplete_start.unwrap_or(state.selections.caret());
                    let text = state.materialized_text(&self.view);
                    self.emit(
                        shell,
                        EditorAction::Complete {
                            buffer_id: self.view.buffer_id,
                            expected_revision: self.view.revision,
                            start,
                            end: state.selections.caret(),
                            prefix: text[start..state.selections.caret()].to_owned(),
                            candidate: (*candidate).clone(),
                        },
                    );
                } else if state.autocomplete_selected == matches.len()
                    && !state.autocomplete_query.trim().is_empty()
                {
                    let start = state.autocomplete_start.unwrap_or(state.selections.caret());
                    let target = state.autocomplete_query.trim().to_owned();
                    self.emit(
                        shell,
                        EditorAction::open_link(
                            &self.view,
                            LinkNavigation {
                                target,
                                alias: None,
                                anchor: None,
                                by_id: false,
                                span: flavite_syntax::text::Span::new(
                                    flavite_syntax::TextByte(start),
                                    flavite_syntax::TextByte(state.selections.caret()),
                                ),
                                create_if_unresolved: true,
                            },
                        ),
                    );
                }
                state.close_autocomplete();
                state.ensure_caret_visible(&self.view.text);
                true
            }
            _ => false,
        }
    }
}

/// Widget-local interaction state. Text and mutations remain Session-owned.
#[derive(Debug, Default)]
pub struct EditorState {
    view_key: Option<(u128, u64)>,
    buffer_id: Option<u64>,
    revision: Option<u64>,
    link_spans: Vec<LinkSpan>,
    decorations: Vec<flavite_syntax::ScannedSpan>,
    /// Structure source (RFC-0011 S5): the segment-scoped cache owned here,
    /// defined in flavite-syntax — the only structure producer (RFC-0011
    /// S6). It consumes the shared `StructureText` seam (implemented by
    /// `DocumentText`), so the widget never links tree-sitter or depends on
    /// the whole-document bridge on the typing path.
    segment: flavite_syntax::segment::SegmentIndex,
    /// Whether the D10 degradation warning has been emitted for this widget
    /// instance: the segment cache warns once at `warn` when it degrades to
    /// plain mode after repeated sync failures (spans dropped for the
    /// session).
    segment_plain_warned: bool,
    /// One materialized copy per view revision, shared by the user-paced
    /// interaction paths (selection/word-bound/autocomplete APIs that take
    /// `&str`). It is populated lazily, never on the plain-mode typing
    /// path; all shaping, line geometry, structure, and paint queries go to
    /// the tree. `RefCell` so the read-only frame paths (`draw`) share the
    /// cache with the mutations (`layout`, `update`).
    materialized_text: std::cell::RefCell<Option<(u64, std::sync::Arc<str>)>>,
    resolutions_present: bool,
    resolution_snapshot: Option<Arc<HashMap<String, LinkResolution>>>,
    selections: EditorSelections,
    focused: bool,
    ime_active: bool,
    selecting: bool,
    modifiers: Modifiers,
    autocomplete_start: Option<usize>,
    autocomplete_query: String,
    autocomplete_selected: usize,
    autocomplete_matches: std::cell::RefCell<Option<CompletionCache>>,
    viewport: Viewport,
    composition: Option<Composition>,
    interaction_sequence: u64,
    controlled_pending: bool,
    controlled_ack: u64,
    /// Persistent shaping of the visible viewport band (RFC-0008 S2; see
    /// [`ShapingCacheV2`]).
    shaping: Option<ShapingCacheV2>,
    /// Last interaction-snapshot publication instant (drag coalescing).
    last_publish: Option<Instant>,
    /// The active type settings, synced from the widget in `diff` (W11).
    type_metrics: TypeMetrics,
    /// The caret byte offset at which [`EditorState::ensure_caret_visible`]
    /// last ran. Re-running it every frame would snap the viewport back to
    /// the caret, cancelling wheel/scrollbar scrolling away from it.
    last_ensured_caret: usize,
    /// Live scrollbar-thumb drag, with the pointer's grab offset inside the
    /// thumb. `Some` while the left button holds the thumb.
    scroll_drag: Option<ScrollDrag>,
    /// Sticky visual column for consecutive vertical movements.
    text_width: f32,
    last_click: Option<mouse::Click>,
    selection_unit: SelectionUnit,
    selection_origin: (usize, usize),
    /// The press byte of a Mod-added member while a Mod drag extends it
    /// (E-14); transient geometry, never a second committed representation.
    mod_drag: Option<usize>,
}

#[derive(Debug, Default, Clone, Copy)]
enum SelectionUnit {
    #[default]
    Character,
    Word,
    Line,
}

#[derive(Debug)]
struct CompletionCache {
    candidates: Arc<[CompletionCandidate]>,
    query: String,
    matches: Arc<[CompletionCandidate]>,
}

/// One active scrollbar-thumb drag.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollDrag {
    /// Pointer offset from the thumb's top edge when the drag started.
    grab_offset: f32,
}

/// Font/line-height bits, so a preference change reshapes immediately.
fn shaping_type_bits(metrics: TypeMetrics) -> u64 {
    (metrics.font_size.to_bits() as u64) << 32 | u64::from(metrics.line_height.to_bits())
}

/// The shaped slice around a viewport: one viewport of margin above and
/// below, clamped to the document. Motion within the band never reshapes;
/// the band moves (one reshape) only when the viewport leaves it.
fn band_window(viewport: Viewport, line_count: usize) -> (usize, usize) {
    let visible = viewport.visible_lines.max(1);
    let start = viewport
        .first_line
        .saturating_sub(visible)
        .min(line_count.saturating_sub(1));
    let end = viewport
        .first_line
        .saturating_add(visible.saturating_mul(2))
        .min(line_count);
    (start, end.saturating_sub(start).max(1))
}

/// Logical-line start byte offsets within a slice, using the same `\n`
/// paragraph split the editor's line index uses. Shaped `line_i` and
/// `Cursor.line` indexes resolve through these; an index past the `\n`
/// paragraph count (possible when a shaper splits further, e.g. on
/// paragraph-separator characters) falls back to the slice end, matching the
/// historical `line_start_byte` behavior.
/// Band-local only: the slice is the band text (O(band)), never the whole
/// document (RFC-0011 S4 — the full-document line scan is gone).
pub(crate) fn shape_line_starts(visible: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    if !visible.is_empty() {
        starts.push(0);
        starts.extend(
            visible
                .bytes()
                .enumerate()
                .filter(|&(_, byte)| byte == b'\n')
                .map(|(at, _)| at + 1),
        );
    }
    starts
}

/// The persistent shaping state (RFC-0008 S2, D2): one cosmic-text [`Buffer`]
/// owned per widget instance, with the band's per-line fingerprints and local
/// line starts. Keystrokes splice only changed `BufferLine`s (FR-2 explains);
/// full rebuilds happen only on width/type change, band-identity failure,
/// or self-heal (D10).
struct ShapingCacheV2 {
    /// Persistent shaped buffer: `buffer.lines[i]` mirrors band line `i`.
    buffer: ShapingBuffer,
    /// The band's identity (window, source anchor, revision, band text).
    band: BandState,
    /// Wrap width at the last sync (`f32` bits).
    width_bits: u32,
    /// Font/line-height bits at the last sync.
    type_bits: u64,
    /// Per band-line `(byte_len, fingerprint)` (D1 ground-truth storage; the
    /// splice itself diffs exact line text).
    line_hashes: Vec<(usize, u64)>,
    /// Band-local logical-line start offsets within `band.visible`.
    line_starts: Vec<usize>,
    /// Test-only splice accounting (S2-T3: entering lines constructed once,
    /// exiting lines removed).
    #[cfg(test)]
    stats: SpliceStats,
}

/// The band state (RFC-0008 §5.2 `BandState`).
#[derive(Debug)]
struct BandState {
    /// First logical line index of the band in the document.
    band_start: usize,
    /// Number of logical lines in the band.
    band_lines: usize,
    /// Byte offset of the band's first line in the source text.
    source_start: usize,
    /// The revision the band currently mirrors.
    revision: u64,
    /// The band text (ownership — the source `Arc<str>` is not borrowed).
    visible: String,
}

/// Test-only splice accounting (S2-T3).
#[cfg(test)]
#[derive(Debug, Default)]
struct SpliceStats {
    /// BufferLines newly constructed by the last sync (entering lines).
    constructed: usize,
    /// BufferLines removed by the last sync (exiting lines).
    removed: usize,
}

/// One resolved shaping: the shaped band buffer, the band text, its byte
/// offset in the source, the band's first logical line, and per-line start
/// offsets within the band text.
struct ShapedView<'a> {
    buffer: &'a ShapingBuffer,
    visible: &'a str,
    source_start: usize,
    band_start: usize,
    line_starts: &'a [usize],
}

impl ShapedView<'_> {
    /// Byte offset of logical line `line` within the band text.
    fn line_offset(&self, line: usize) -> usize {
        self.line_starts
            .get(line)
            .copied()
            .unwrap_or(self.visible.len())
    }

    /// Row offset (pixels) of the viewport's first line within the band: the
    /// wrapped rows of band lines above the viewport start. Rows align with
    /// logical-line boundaries, so the first run at or after the viewport's
    /// first line sits exactly at the viewport's top.
    fn paint_offset(&self, viewport: Viewport) -> f32 {
        let first_local = viewport.first_line.saturating_sub(self.band_start);
        self.buffer
            .layout_runs()
            .find(|run| run.line_i >= first_local)
            .map_or(0.0, |run| run.line_top)
    }
}

impl std::fmt::Debug for ShapingCacheV2 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ShapingCacheV2")
            .field("band", &self.band)
            .field("width_bits", &self.width_bits)
            .field("type_bits", &self.type_bits)
            .field("line_hashes.len", &self.line_hashes.len())
            .field("line_starts.len", &self.line_starts.len())
            .finish_non_exhaustive()
    }
}

/// Host-visible per-view interaction state needed by accessibility and
/// composition-aware workspace commands. The text itself remains owned by the
/// revisioned buffer view and is not copied into widget state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorInteractionSnapshot {
    pub sequence: u64,
    pub buffer_id: u64,
    pub revision: u64,
    pub caret: usize,
    pub selection: (usize, usize),
    /// Every live member as `[id, anchor, head]` triples (canonical order;
    /// FEUX-0002 X04: the primary pair above stays for single-selection
    /// consumers).
    pub selections: Vec<[usize; 3]>,
    /// Index into `selections` of the primary member (canonical order and
    /// "primary first" cannot both be implicit; FEUX-0002 E-4/FR-4).
    pub primary: usize,
    pub viewport_anchor: usize,
    pub focused: bool,
    pub composing: bool,
}

/// Inspect the focused custom editor through iced's normal widget operation
/// traversal. The result is absent when no editor currently owns focus.
pub fn inspect_focused_editor()
-> impl iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>> {
    struct Inspect(Option<EditorInteractionSnapshot>);

    impl iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>> for Inspect {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(
                &mut dyn iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>>,
            ),
        ) {
            if self.0.is_none() {
                operate(self);
            }
        }

        fn custom(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            let Some(state) = state.downcast_ref::<EditorState>() else {
                return;
            };
            if !state.focused {
                return;
            }
            let Some(buffer_id) = state.buffer_id else {
                return;
            };
            let Some(revision) = state.revision else {
                return;
            };
            let triples = state.selections.set().to_triples();
            let primary_id = state.selections.primary_id().as_raw();
            let primary = triples
                .iter()
                .position(|triple| triple[0] == primary_id as usize)
                .unwrap_or(0);
            self.0 = Some(EditorInteractionSnapshot {
                sequence: state.interaction_sequence,
                buffer_id,
                revision,
                caret: state.selections.caret(),
                selection: state.selection(),
                selections: triples,
                primary,
                viewport_anchor: 0,
                focused: true,
                composing: state.is_composing(),
            });
        }

        fn finish(
            &self,
        ) -> iced::advanced::widget::operation::Outcome<Option<EditorInteractionSnapshot>> {
            iced::advanced::widget::operation::Outcome::Some(self.0.clone())
        }
    }

    Inspect(None)
}

/// Set the focused editor's selection through iced's normal widget operation
/// path. The byte offsets are validated by the host against the current text
/// snapshot before this operation is dispatched.
pub fn set_focused_editor_selection(
    expected_buffer_id: u64,
    expected_revision: u64,
    anchor: usize,
    focus: usize,
) -> impl iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>> {
    struct SetSelection {
        expected_buffer_id: u64,
        expected_revision: u64,
        anchor: usize,
        focus: usize,
        result: Option<EditorInteractionSnapshot>,
    }

    impl iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>> for SetSelection {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(
                &mut dyn iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>>,
            ),
        ) {
            if self.result.is_none() {
                operate(self);
            }
        }

        fn custom(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            _bounds: Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            let Some(state) = state.downcast_mut::<EditorState>() else {
                return;
            };
            if state.is_composing() {
                return;
            }
            if state.buffer_id != Some(self.expected_buffer_id)
                || state.revision != Some(self.expected_revision)
            {
                return;
            }
            // Offsets were validated by the host against the current text;
            // the caret may sit past the local view until its refresh.
            state
                .selections
                .replace_beyond_text(&[(self.anchor, self.focus)], 0);
            state.focused = true;
            state.ime_active = true;
            self.result = state.interaction_snapshot(None);
        }

        fn finish(
            &self,
        ) -> iced::advanced::widget::operation::Outcome<Option<EditorInteractionSnapshot>> {
            iced::advanced::widget::operation::Outcome::Some(self.result.clone())
        }
    }

    SetSelection {
        expected_buffer_id,
        expected_revision,
        anchor,
        focus,
        result: None,
    }
}

/// Focus the matching editor instance through iced's widget operation path.
/// The host captures the buffer incarnation as a revision pair so a late
/// native action cannot focus a replacement note in the same widget slot.
pub fn focus_editor(
    expected_buffer_id: u64,
    expected_revision: u64,
    expected_bounds: Option<Rectangle>,
) -> impl iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>> {
    struct FocusEditor {
        expected_buffer_id: u64,
        expected_revision: u64,
        expected_bounds: Option<Rectangle>,
        result: Option<EditorInteractionSnapshot>,
    }

    impl iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>> for FocusEditor {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(
                &mut dyn iced::advanced::widget::Operation<Option<EditorInteractionSnapshot>>,
            ),
        ) {
            if self.result.is_none() {
                operate(self);
            }
        }

        fn custom(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            bounds: Rectangle,
            state: &mut dyn std::any::Any,
        ) {
            let Some(state) = state.downcast_mut::<EditorState>() else {
                return;
            };
            if self
                .expected_bounds
                .is_some_and(|expected| !bounds.contains(expected.center()))
                || state.is_composing()
                || state.buffer_id != Some(self.expected_buffer_id)
                || state.revision != Some(self.expected_revision)
            {
                return;
            }
            state.focused = true;
            state.ime_active = true;
            self.result = state.interaction_snapshot(None);
        }

        fn finish(
            &self,
        ) -> iced::advanced::widget::operation::Outcome<Option<EditorInteractionSnapshot>> {
            iced::advanced::widget::operation::Outcome::Some(self.result.clone())
        }
    }

    FocusEditor {
        expected_buffer_id,
        expected_revision,
        expected_bounds,
        result: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Composition {
    start: usize,
    end: usize,
    preedit: String,
    selection: Option<std::ops::Range<usize>>,
}

mod paint;
mod shaping;
mod state;
#[cfg(test)]
mod tests;
mod widget_impl;

pub(crate) use shaping::HUGE_TEXT_THRESHOLD;
pub use shaping::{bridge_structure_spans_for_perf, shape_for_test};

pub(crate) use paint::caret_position;
pub(crate) use shaping::shape_text;
use widget_impl::autocomplete_count;
