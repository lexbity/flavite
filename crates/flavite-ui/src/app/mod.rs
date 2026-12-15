//! The iced application host for the Flavite workspace (RFC-0003 W02).
//!
//! `App` owns the authoritative [`WorkspaceState`], the toolkit adapter,
//! and the host registries. Widget events become host messages; layout
//! truth changes only through the flavite-workspace reducer. Shell
//! rendering lives in [`crate::workspace_shell`].

use crate::host::commands as host_commands;
use crate::host::context::ContextRegistry;
use crate::host::documents::{AttachDecision, DocumentRegistry};
use crate::operation::OperationPump;
use crate::palette::matching_specs;
use crate::subscription;
use crate::workspace::{Adapter, StripMenu, gestures};
use flavite_api::queries::NoteCatalogEntry;
use flavite_api::{ExecutionResult, Flavite, Invocation, LocalResult, Origin, VaultConfig};
use flavite_editor::{EditorAction, EditorInteractionSnapshot, EditorView};
use flavite_settings::value::SettingValue;
use flavite_settings::{MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH};
use flavite_workspace::{
    Effect, GroupId, Ids, LayoutAction, NoteLocator, Outcome, SplitId, TabId, WorkspaceState,
};
use iced::{Subscription, Task, keyboard};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

/// Outstanding notice credits per poll (W03: bounded credit-based polling)
/// — the same bound as the core ledger, imported rather than duplicated.
const NOTICE_CREDIT_CAPACITY: usize = flavite_api::MAX_NOTICE_ACKS;
/// Completions routed per pump tick; the rest wait in the backlog (NFR-08).
const MAX_COMPLETION_ROUTING_PER_PUMP: usize = 64;
use std::path::PathBuf;

/// The note picker overlay state.
#[derive(Debug, Clone, Default)]
pub struct Picker {
    /// Whether the overlay is open.
    pub open: bool,
    /// Query text.
    pub query: String,
    /// Selected row.
    pub selected: usize,
    /// When set, the picker replaces this note tab in place (W10 open in
    /// this tab) instead of opening a new tab; the replaced note enters the
    /// tab's Back history.
    pub replace_tab: Option<TabId>,
}

/// The profile chooser overlay state (FEUX-0003 E-15): a picker-style
/// surface listing saved profiles by name. Enter applies the selection.
#[derive(Debug, Clone, Default)]
pub struct ProfilePickerState {
    /// Filter text.
    pub query: String,
    /// Selected row.
    pub selected: usize,
}

/// Lossless notice retained until the user dismisses its visible entry.
#[derive(Debug, Clone)]
pub struct NoticePresentation {
    /// Stable core acknowledgement token.
    pub id: flavite_api::NoticeId,
    /// Typed notice event.
    pub event: flavite_api::Event,
}

#[derive(Debug, Clone)]
pub(crate) struct LinkVerdictSnapshot {
    incarnation: u64,
    buffer_id: u64,
    revision: u64,
    values: std::sync::Arc<std::collections::HashMap<String, flavite_editor::LinkResolution>>,
}

/// Run-ready application state. `Flavite` owns the only Session and buffer
/// authority; the workspace model owns layout truth.
pub struct App {
    /// Transient, target-bound source-editor command layer.
    pub context_mode: crate::host::context_mode::ContextHost,
    pub flavite: Option<Flavite>,
    root: PathBuf,
    pub workspace: WorkspaceState,
    pub adapter: Adapter,
    pub notes: DocumentRegistry,
    /// Context tool state: bindings, effective sources, and query states.
    pub contexts: ContextRegistry,
    pub reading: crate::host::reading::ReadingHost,
    /// RFC-0006 S01: per-view literal find/replace state and match pages.
    pub(crate) catalog_host: crate::host::catalog::CatalogHost,
    pub note_search: crate::host::note_search::NoteSearchHost,
    /// FEUX-0002 X06: match-driven selection drafts/previews (E-10/E-11).
    pub selection_search: crate::host::selection_search::SelectionSearchHost,
    /// FEUX-0004 X03: command argument drafts (E-11).
    pub command_args: crate::host::command_args::CommandArgsHost,
    /// FEUX-0002 X07: the content-free diagnostics ring and the burst-hint
    /// banner state (E-15).
    pub diagnostics: crate::host::editor_diagnostics::DiagnosticsHost,
    /// The monotonic clock for the pure statechart's burst window (X07).
    /// Injected here so every host call forwards a coherent `now_ms`.
    started_at: std::time::Instant,
    /// RFC-0006 §6.10: per-tab pending encoding decisions and repairs.
    pub encoding: crate::host::encoding::EncodingHost,
    pub input_chains: BTreeMap<TabId, crate::host::input::InputChain>,
    /// Semantic link insertion gestures (W05).
    pub linking: crate::host::linking::LinkIntents,
    /// Graph view host: per-tab camera/selection/pins/geometry (W07).
    pub graph: crate::host::graph::GraphHost,
    /// Saved-content search states (W10).
    pub search: crate::host::search::SearchHost,
    /// RFC-0006 S07: vault source Find / replacement preview states.
    pub replace: crate::host::replace::ReplaceHost,
    /// RFC-0006 S08: durable replacement operations inventory.
    pub replace_operations: crate::host::operations::OperationsHost,
    /// Local-history listings (W10).
    pub history: crate::views::history::HistoryHost,
    /// Per-view back/forward navigation (W10).
    pub nav: crate::host::navigation::NavHost,
    /// RFC-0006 S04: session-local open-destination memory (D-03). Never
    /// persisted; restore recomputes from acknowledged document focus.
    pub open_memory: crate::host::open_intents::OpenMemory,
    /// Per-group tab-selection history (the tab strip's Back/Forward).
    pub tab_nav: crate::host::tab_nav::TabSelectionNav,
    /// One modal dialog, when open (W10).
    pub dialog: Option<crate::host::dialogs::Dialog>,
    /// No-vault start screen state (FR-22).
    pub start: crate::host::dialogs::StartState,
    /// Notes view filter text per tab.
    notes_filters: BTreeMap<TabId, String>,
    /// Search tabs whose input focus was already requested once (W10): the
    /// pane mounts a frame after the open commit, so the pump re-issues the
    /// focus exactly once per tab.
    search_focus_tried: BTreeSet<TabId>,
    /// Unified candidate snapshot, rebuilt with the catalog (W10).
    /// Shared rich candidate snapshot for all editor widgets (RFC-0006 S05).
    /// Last admitted (buffer, revision, sequence) resolver query per view.
    pub(crate) link_verdict_requests: BTreeMap<TabId, (u64, u64, u64, u64)>,
    link_verdict_sequences: BTreeMap<TabId, u64>,
    /// Exact resolver snapshot per view and source revision.
    pub(crate) link_verdicts: BTreeMap<TabId, LinkVerdictSnapshot>,
    /// Device-local workspace persistence (W06).
    pub persistence: crate::host::persistence::PersistenceHost,
    /// Interface appearance: theme, scale, editor type, reduced motion,
    /// shortcut overrides (W11).
    pub appearance: crate::host::appearance::AppearanceHost,
    /// The Settings tab host (RFC-0007 S6): resolved document view plus
    /// per-tab search/selection state.
    pub settings: crate::host::settings::SettingsHost,
    /// The active close decision (W12), when a final dirty/conflicted view
    /// needs an explicit safety outcome before its tab may disappear.
    pub closing: Option<crate::host::closing::ClosePlan>,
    /// Tabs still awaiting decisions in a group/quit close sequence.
    pub close_queue: Vec<TabId>,
    /// The quit schedule (W12), when the window close request is being
    /// resolved through document decisions, operation flushes, and the
    /// layout flush.
    pub shutdown: Option<crate::host::shutdown::ShutdownPlan>,
    /// Named layouts carried for the next layout save (W06).
    pub named_layouts: Vec<flavite_workspace::NamedLayout>,
    pub picker: Picker,
    /// The profile chooser overlay (FEUX-0003 E-15); `None` when closed.
    pub profile_picker: Option<crate::app::ProfilePickerState>,
    /// Presentation state for the collapsible vault navigator and app menus.
    /// Open/width truth lives in the device preferences; the preview here is
    /// the live drag width before its commit.
    pub sidebar_filter: String,
    pub vault_search: crate::host::vault_search::VaultSearchHost,
    pub file_browser: crate::host::file_browser::FileBrowser,
    pub sidebar_bounds: BTreeMap<String, iced::Rectangle>,
    pub resizing_sidebar: bool,
    sidebar_width_preview: Option<f32>,
    pub menu_bar_visible: bool,
    use_workbench_default: bool,
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_selected: usize,
    pub strip_menu: Option<(GroupId, StripMenu)>,
    pub gesture: gestures::TabGesture,
    pub resize_preview: BTreeMap<SplitId, u32>,
    pub resizing_split: Option<SplitId>,
    /// Actual mounted geometry, used by both paint projection and pointer hits.
    pub workspace_bounds: iced::Rectangle,
    pub group_bounds: BTreeMap<GroupId, iced::Rectangle>,
    pub editor_bounds: BTreeMap<TabId, iced::Rectangle>,
    pub menu_selected: usize,
    pub pointer: Option<iced::Point>,
    pub drag_revision: Option<u64>,
    /// Set by pointer handling when something observable changed (resize
    /// preview, drag start, status); gates the per-move semantics rebuild.
    pointer_feedback: bool,
    /// Set when the window/workspace bounds changed; gates the geometry
    /// re-solve that used to run on every message.
    pub(crate) window_geometry_dirty: bool,
    /// Ticketed acquisition state machine (RFC-0004 §6.4, D9).
    /// Saved-layout restore waits for the first terminal catalog outcome
    /// (W-D): `plan_restore` validates membership against the catalog,
    /// which is no longer synchronously available on the attach turn.
    restore_pending: bool,
    /// A New-note dialog was opened from a task-free path; serve its input
    /// focus on the next update turn (see `update`).
    pub(crate) dialog_focus_pending: bool,
    pub operations: OperationPump,
    /// Completions routed past the per-pump turn budget; the next pump tick
    /// continues (NFR-08: UI event-loop work is budgeted, never lost).
    completion_backlog: VecDeque<flavite_api::OperationCompletion>,
    pub status: String,
    /// Visible lossless notices awaiting explicit presentation acknowledgement.
    pub notices: VecDeque<NoticePresentation>,
    reconcile_progress: Option<(u32, u32)>,
    window_size: iced::Size,
    /// Whether the window is currently maximized (client-side chrome).
    window_maximized: bool,
    /// Accessibility node routing map, rebuilt after every commit.
    pub a11y_nodes: BTreeMap<accesskit::NodeId, crate::accessibility::NodeTarget>,
    pub(crate) a11y_text_cache: std::cell::RefCell<crate::accessibility::text::EditorTextCache>,
}

/// Host messages. Widget events surface here and reduce through the
/// workspace model or the host catalog.
#[derive(Debug, Clone)]
pub enum Message {
    VaultSearch(crate::host::vault_search::VaultSearchMessage),
    ReplaceInspect {
        tab: TabId,
        item_id: u64,
    },
    ReplaceCollapse {
        tab: TabId,
        path: String,
    },
    FileBrowser(crate::host::file_browser::BrowserMessage),
    EditorHistory(crate::host::editor_history::HistoryMessage),
    ContextMode(crate::host::context_mode::ContextMessage),
    ContextNative {
        tab: TabId,
        incarnation: u64,
        request: flavite_editor::context::ContextRequest,
    },
    ToggleSidebar,
    SidebarResizeBegin,
    SidebarToTab,
    NotesToSidebar(TabId),
    SidebarFilter(String),
    SidebarControlBounds(String, iced::Rectangle),
    Keyboard(keyboard::Event),
    WorkspaceBounds(iced::Rectangle),
    GroupBounds(GroupId, iced::Rectangle),
    EditorBounds(TabId, iced::Rectangle),
    MenuClose,
    MenuNext(bool),
    MenuPick(usize),
    MenuFocus(usize),
    ActivateTab(TabId),
    CloseTab(TabId),
    CancelGesture,
    ResizeBegin(SplitId),
    /// Native editor actions carry the captured view and revision guard.
    AccessibleSelection {
        tab: TabId,
        incarnation: u64,
        revision: u64,
        anchor: usize,
        head: usize,
    },
    Mouse(iced::mouse::Event),
    Pump,
    WindowEvent(iced::window::Event),
    /// Client-side window controls (the shell draws its own title bar).
    WindowMinimize,
    WindowToggleMaximize,
    /// Begin an interactive move from the shell's drag region.
    WindowDrag,
    /// Begin an interactive resize from the shell's corner grip.
    WindowResizeBegin,
    /// The shell's close control runs the same quit schedule as the (still
    /// delivered) OS close request.
    WindowClose,
    /// The maximize-state poll that keeps the shell control's icon honest.
    WindowMaximized(bool),
    /// Open a hardcoded external URL (About links) through the OS handler.
    OpenExternalUrl(String),
    /// Tab-selection history: step the group's active-tab history back or
    /// forward (the tab strip's Back/Forward, W10).
    TabNavigateBack(GroupId),
    TabNavigateForward(GroupId),
    /// A typed layout transaction.
    Layout(flavite_workspace::LayoutAction),
    /// The OS color scheme changed (W11 System theme).
    SystemTheme(iced::theme::Mode),
    /// A Settings tab message (RFC-0007 S6).
    Settings(crate::host::settings::SettingsMessage),
    /// The native theme-package dialog resolved (xpi themes).
    ThemePackagePicked(Option<std::path::PathBuf>),
    /// FEUX-0003 X07: The native profile import dialog resolved.
    ProfileImportPicked(Option<std::path::PathBuf>),
    /// FEUX-0003 X07: The native profile export dialog resolved.
    ProfileExportPicked(Option<(String, std::path::PathBuf)>),
    /// Begin a close for one tab (W12): decide or close.
    RequestCloseTab(TabId),
    /// Begin a close for a whole group (W12): plan per tab.
    RequestCloseGroup(GroupId),
    /// The user's decision for the active close plan (W12).
    CloseDecision(crate::host::closing::CloseDecision),
    /// Keep the document open; cancel the active close plan (W12).
    CloseKeepOpen,
    /// Arm or disarm the destructive discard confirmation (W12); arming
    /// captures the current revision the user actually sees.
    CloseDiscardArm(bool),
    /// Execute the armed revision-bound discard (W12).
    CloseDiscardConfirm,
    /// Resolve a conflicted buffer through the core policy (W12).
    ConflictResolve {
        tab: TabId,
        resolution: String,
    },
    /// Apply the confirmed merged text of a prepared merge (W12).
    MergeApply,
    /// Restore or discard a retained recovery copy (W12).
    RecoveryResolve {
        path: String,
        restore: bool,
    },
    /// Shutdown schedule steps and choices (W12).
    Shutdown(crate::host::shutdown::ShutdownMessage),
    /// Open a real view kind in the focused group.
    NewViewInFocused(flavite_workspace::ViewKind),
    EditorInput {
        tab: TabId,
        incarnation: u64,
        input: flavite_editor::input::CapturedInput,
    },
    /// Clipboard reads resume interpretation at the effect boundary (X04
    /// clipboard seam).
    EditorClipboard(crate::host::editor_clipboard::ClipboardMessage),
    /// RFC-0006 §6.10: typed encoding decisions routed to the encoding host.
    Encoding(crate::host::encoding::EncodingMessage),
    /// RFC-0006 S01: literal find/replace host messages.
    NoteSearch(crate::host::note_search::NoteSearchMessage),
    /// FEUX-0002 X06: match-selection host messages.
    SelectionSearch(crate::host::selection_search::SelectionSearchMessage),
    /// FEUX-0004 X03: command-args draft host messages.
    CommandArgs(crate::host::command_args::CommandArgsMessage),
    /// FEUX-0002 X07: diagnostics ring and burst-hint host messages.
    EditorDiagnostics(crate::host::editor_diagnostics::DiagnosticsMessage),
    ToggleNoteMode(TabId),
    RetryReading(TabId),
    ToggleSourcePreview(TabId),
    AppMenu,
    ReadControlBounds {
        tab: TabId,
        document: std::sync::Arc<flavite_api::ReadSnapshot>,
        role: &'static str,
        start: usize,
        rect: iced::Rectangle,
    },
    ReadBlockBounds {
        tab: TabId,
        hash: [u8; 32],
        start: usize,
        rect: iced::Rectangle,
    },
    ReadScrolled {
        tab: TabId,
        offset: f32,
    },
    ReadActivate {
        tab: TabId,
        document: std::sync::Arc<flavite_api::ReadSnapshot>,
        start: usize,
    },
    OutlineNavigate {
        tab: TabId,
        document: std::sync::Arc<flavite_api::ReadSnapshot>,
        byte: usize,
    },
    StructureEdit {
        tab: TabId,
        document: std::sync::Arc<flavite_api::ReadSnapshot>,
        command: &'static str,
        args: serde_json::Value,
    },
    PropertyDraft {
        tab: TabId,
        document: std::sync::Arc<flavite_api::ReadSnapshot>,
        key: String,
        value: String,
    },
    PropertyApply {
        tab: TabId,
        document: std::sync::Arc<flavite_api::ReadSnapshot>,
        key: String,
    },
    ExternalOpened(Result<(), String>),
    /// Open a Preview/Backlinks tool with its D-04 default binding.
    OpenContextView {
        view: flavite_workspace::ContextViewKind,
        group: Option<GroupId>,
    },
    /// Rebind an existing context tool (follow document, pin source, ...).
    SetContextBinding {
        tab: TabId,
        binding: flavite_workspace::ContextBinding,
    },
    /// Force one tool to re-query its current source (retry).
    RequeryContext {
        tab: TabId,
    },
    /// Open a note chosen from a context tool row.
    OpenNoteFromContext {
        locator: NoteLocator,
    },
    EditSourceFromContext {
        locator: NoteLocator,
    },
    /// Insert a link to this note at the acknowledged writing target (W05).
    InsertLink {
        locator: NoteLocator,
    },
    /// Insert a link to the picked note instead of opening it (Ctrl+Enter).
    PickerInsert(usize),
    /// Commit the confirmed semantic link plan.
    ConfirmLinkInsert,
    /// Cancel the pending/confirmed semantic link gesture.
    CancelLinkInsert,
    /// Open (or focus) a note through the typed D-03 open-intent policy
    /// (RFC-0006 S04). One intent type controls every navigation surface.
    OpenIntent(crate::host::open_intents::OpenIntent),
    /// One typed graph widget message for an exact view incarnation (W07).
    GraphAction {
        tab: TabId,
        incarnation: u64,
        message: crate::graph::renderer::GraphMessage,
        key: flavite_graph::RenderKey,
    },
    /// One graph command from a button, keyboard, menu, or a11y row.
    GraphNodeCommand {
        tab: TabId,
        incarnation: u64,
        key: flavite_graph::RenderKey,
        command: crate::host::graph::GraphCommand,
    },
    GraphCommand {
        tab: TabId,
        command: crate::host::graph::GraphCommand,
    },
    /// D-02: create the selected unresolved graph node's note through the
    /// explicit, validated new-note dialog (never implicit creation).
    CreateFromNode(TabId),
    /// D-02: locate a note for the selected unresolved graph node through
    /// the picker, prefilled with the link target.
    LocateFromNode(TabId),
    /// Observed bounds of a mounted graph surface (hit + harness mapping).
    GraphBounds(TabId, iced::Rectangle),
    /// Observed bounds of the graph activation-contract notice row (D-02
    /// dismissible explanation; harness/native input reachability).
    GraphNoticeBounds(TabId, iced::Rectangle),
    GraphFilterBounds {
        tab: TabId,
        field: crate::graph::filters::FilterField,
        bounds: iced::Rectangle,
    },
    InspectGraphOccurrence {
        tab: TabId,
        incarnation: u64,
        key: flavite_graph::RenderKey,
        index: usize,
    },
    GraphFilterInput {
        tab: TabId,
        incarnation: u64,
        field: crate::graph::filters::FilterField,
        value: String,
    },
    /// Toggle a group strip's inline menu row.
    GroupMenu(GroupId, StripMenu),
    /// Open the top menu bar entry (W10 standard menus).
    TopMenu(crate::workspace::StripMenu),
    // ---- W10: Notes view ----
    /// Edit the Notes view filter for one tab.
    NotesFilter {
        tab: TabId,
        value: String,
    },
    // ---- W10: Search view ----
    SearchQuery {
        tab: TabId,
        value: String,
    },
    SearchSubmitNow {
        tab: TabId,
    },
    SearchNextPage {
        tab: TabId,
    },
    SearchRefresh {
        tab: TabId,
    },
    SearchSetMode {
        tab: TabId,
        mode: crate::host::search::SearchPanelMode,
    },
    // ---- RFC-0006 S07: vault source Find / replacement preview ----
    ReplaceEdit {
        tab: TabId,
        field: crate::host::replace::ReplaceField,
        value: String,
    },
    ReplaceToggle {
        tab: TabId,
        flag: crate::host::replace::ReplaceFlag,
    },
    ReplaceSetMode {
        tab: TabId,
        mode: crate::host::replace::ReplacePanelMode,
    },
    ReplaceSubmitNow {
        tab: TabId,
    },
    ReplaceNextPage {
        tab: TabId,
    },
    ReplaceRunPreview {
        tab: TabId,
    },
    ReplaceSelect {
        tab: TabId,
        target: crate::host::replace::PreviewTarget,
        selection: crate::host::replace::SelectAction,
    },
    /// RFC-0006 S08: apply the sealed preview (frozen selection).
    ReplaceApply {
        tab: TabId,
        target: crate::host::replace::PreviewTarget,
    },
    /// RFC-0006 S08: cancel the durable job.
    ReplaceCancel {
        tab: TabId,
        job_id: String,
    },
    /// RFC-0006 S08: resume the durable job.
    ReplaceResume {
        tab: TabId,
        job_id: String,
    },
    /// RFC-0006 S09: start a guarded Revert action epoch for the job.
    ReplaceRevert {
        tab: TabId,
        job_id: String,
    },
    /// Focus the Replace tab owning a durable job.
    ReplaceFocusTab {
        tab: TabId,
    },
    // ---- W10: History view ----
    HistoryRefresh {
        tab: TabId,
    },
    HistoryRestore {
        tab: TabId,
        hash: String,
    },
    // ---- W10: navigation ----
    NavigateBack(TabId),
    NavigateForward(TabId),
    // ---- W10: dialogs and menubar actions ----
    /// Open a note through the native file dialog.
    OpenNoteDialog,
    /// Open the new-note dialog.
    NewNoteDialog,
    /// Open the rename/move dialog for the focused note tab.
    RenameDialog,
    AboutDialog,
    /// Edit the active dialog's text field.
    DialogInput(String),
    /// Commit the active dialog.
    DialogSubmit,
    /// Dismiss the active dialog.
    DialogCancel,
    /// Result of the native open-note file dialog.
    NotePicked(Option<std::path::PathBuf>),
    // ---- W10: no-vault start screen (FR-22) ----
    /// Open the native folder dialog for vault selection.
    VaultDialog,
    /// Result of the native vault folder dialog.
    VaultPicked(Option<std::path::PathBuf>),
    /// Edit the typed vault path on the start screen.
    VaultPathInput(String),
    /// Open (or adopt) the vault at this root.
    StartOpenVault(std::path::PathBuf),
    /// Open the rename dialog from a detected-rename notice.
    ReviewRenameNotice(flavite_api::NoticeId),
    /// A tab was pressed (activation + drag candidate).
    TabPressed(TabId),
    PaletteOpen,
    PaletteClose,
    PaletteQuery(String),
    PaletteNext,
    PalettePrevious,
    PaletteSubmit,
    /// A palette result row was clicked.
    PalettePick(usize),
    PickerOpen,
    PickerClose,
    PickerQuery(String),
    PickerNext,
    PickerPrevious,
    PickerSubmit,
    /// A picker result row was clicked.
    PickerPick(usize),
    /// Open the profile chooser overlay (FEUX-0003 E-15).
    ProfilePickerOpen,
    ProfilePickerClose,
    ProfilePickerQuery(String),
    ProfilePickerNext,
    ProfilePickerPrevious,
    ProfilePickerSubmit,
    /// A profile chooser row was clicked: apply that profile.
    ProfilePickerPick(usize),
    /// Dispatch a host (UI) command by catalog id.
    RunHostCommand(&'static str),
    /// Dispatch a core command through the API for the focused note tab.
    RunCoreCommand(&'static str),
    /// Reload the note catalog snapshot.
    RefreshCatalog,
    /// Dismiss a notice after its entry has been presented in the shell.
    AcknowledgeNotice(flavite_api::NoticeId),
    /// Apply a typed editor action from one exact view incarnation.
    EditorAction {
        tab: TabId,
        incarnation: u64,
        action: EditorAction,
    },
    /// A menu-initiated selection/caret command (W10 Selection menu).
    /// `usize::MAX` means "end of text"; the handler resolves against the
    /// live buffer and routes through the acknowledged interaction path.
    SelectionCommand {
        tab: TabId,
        anchor: usize,
        head: usize,
    },
}

/// Catalog acquisition state (RFC-0004 §6.4, D9): the catalog is a
/// ticketed QueryService read, so the host turn never blocks on it.
/// `Loading` never clears an existing ready snapshot (no picker flicker);
/// `Failed` is visible retryable text while the snapshot stays served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogStatus {
    /// No vault attached yet (or nothing ever requested).
    Empty,
    /// A ticket is admitted; the previous snapshot (if any) keeps serving.
    Loading,
    /// Snapshot served from index `epoch`/`generation`; `truncated` means
    /// the vault holds more notes than the 50k catalog bound (R9).
    Ready {
        epoch: u64,
        generation: u64,
        truncated: bool,
    },
    /// The last acquisition failed with a retryable message.
    Failed { message: String },
}

/// `VaultChanged` catalog pulses coalesce to at most one ticket per window.
pub const CATALOG_REFRESH_THROTTLE: Duration = Duration::from_secs(1);

mod boot;
mod commands;
mod conflicts;
mod dispatch;
mod navigation;
mod pump;
#[cfg(test)]
mod tests;
mod update;
