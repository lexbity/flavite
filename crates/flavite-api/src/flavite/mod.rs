//! Flavite facade — owns Session and command registry (§4.5, D16).
//!
//! This module provides the main public API facade that owns:
//! - The headless Session (from flavite-vault)
//! - The command registry
//! - Revisioned read views
//!
//! All external consumers (GUI, CLI, future plugins) interact with the core
//! system through this facade.

use crate::command::{
    ArgSchema, CommandDispatchError, CommandHandler, CommandRegistry, CommandSpec, Invocation,
};
use crate::result::{
    ExecutionResult, LocalError, LocalResult, LocalSuccess, RejectedResult, RejectionReason,
};
use crate::types::{ApiVaultRef, RequestId};
use flavite_buffer::revision::{BufferId, Revision};
use flavite_vault::open::Vault;
use flavite_vault::session::{Session, SessionCommand, SessionError, SessionResult};
use flavite_vault::sync::{MutexExt, WAIT_TICK, wait_result_recovering};
use flavite_vault::types::{Epoch, Generation, VaultConfig, VaultIdentity};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use thiserror::Error;

/// Re-export vault types for API consumers.
pub use flavite_vault::types::{ReconcileMode, ReconcileScope};

pub(super) type HandlerRegistration = (&'static str, &'static str, ArgSchema, CommandHandler);
/// Outstanding-notice ledger capacity (NFR-18). The host's per-poll
/// credit budget is derived from this single constant.
pub const MAX_NOTICE_ACKS: usize = 256;

/// Command ids whose effect is a read over the authorized note universe
/// (§6.1: search/source-find/text-find/replace-preview gates). The registry
/// applies ReadNotes to these instead of the write default.
pub(super) const READ_NOTES_COMMAND_IDS: &[&str] = &[
    "note.open",
    "note.history",
    "buffer.history_page",
    "note.reopen_encoding",
    "text.prepare_replace",
    "text.find",
    "search.start",
    "search.page",
    "search.refresh",
    "search.close",
    "source_find.start",
    "source_find.page",
    "source_find.close",
    "replace.preview",
    "replace.select",
    "replace.status",
    "replace.preview_close",
    "replace.job_status",
    "editor.issue_operation",
    "editor.cancel_operation",
    "editor.cancel_selection",
    "editor.keep_primary",
    "editor.collapse",
    "editor.clear_selection",
    "editor.select_word",
    "editor.select_line",
    "editor.copy",
    "editor.insert_start",
    "editor.insert_end",
    "editor.insert_line_start",
    "editor.insert_line_end",
    "editor.toggle_caret",
    "editor.move",
    "editor.find_char",
    "editor.add_caret_above",
    "editor.add_caret_below",
    "editor.rotate_primary",
    "editor.flip_selections",
    "editor.trim_selections",
    "editor.invert_selections",
    "editor.goto_line",
    "text.replace_plan",
];

/// Stable token for one notice presentation acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NoticeId(pub u64);

/// Event delivered to a host. Pulses have no token; lossless notices retain
/// theirs until the host confirms that they were presented.
#[derive(Debug, Clone, PartialEq)]
pub struct EventDelivery {
    /// Stable acknowledgement token for notices, absent for pulses.
    pub notice_id: Option<NoticeId>,
    /// Typed event payload.
    pub event: crate::Event,
}

/// Result of opening a vault.
#[derive(Debug)]
pub struct OpenVaultResult {
    /// The vault reference.
    pub vault: ApiVaultRef,
    /// The epoch.
    pub epoch: Epoch,
    /// The generation.
    pub generation: Generation,
}

/// A handle to the Flavite API.
///
/// This is the main entry point for interacting with a vault through the
/// public API. It owns the Session and provides typed command dispatch,
/// revisioned read views, and typed command dispatch.
#[derive(Debug)]
pub struct Flavite {
    /// The underlying Session.
    pub(crate) session: Arc<Session>,
    /// Command registry.
    command_registry: CommandRegistry,
    /// Serializes commands and worker completion processing on the host turn.
    ingress: Mutex<()>,
    /// Public request IDs corresponding to Session worker IDs.
    operation_ids: Mutex<HashMap<RequestId, RequestId>>,
    /// Public operations still awaiting a terminal result.
    pending_requests: Mutex<HashSet<RequestId>>,
    /// Completions collected while waiting for another operation.
    terminal_backlog: Mutex<HashMap<RequestId, ExecutionResult>>,
    /// Wake edge for [`Flavite::wait_for_operation`], paired with
    /// `terminal_backlog` — NOT with the Session's completion queue: the
    /// api tier's mutex is the backlog, so condvar duplication across the
    /// two tiers is deliberate correctness, not drift (Q5/FR-9: a condvar
    /// shared across different mutexes would be a bug).
    backlog_cv: Condvar,
    /// Notices delivered to consumers, retained until presentation ack.
    notice_acks: Mutex<
        std::collections::BTreeMap<NoticeId, (crate::Event, flavite_vault::channels::Notice)>,
    >,
    next_notice_id: AtomicU64,
    /// The API vault reference.
    vault_ref: ApiVaultRef,
    /// Whether the vault is read-only.
    pub(crate) read_only: bool,
    /// Keeps root ownership and actor resources alive for `open_root` callers.
    owned_vault: Option<Vault>,
    /// Bounded asynchronous context query service (W04).
    pub(crate) queries: crate::query_service::QueryService,
    /// Device-local user state (W06); `None` without an OS data directory.
    pub(crate) user_state: Option<flavite_vault::user_state::UserStateStore>,
    /// Device-local installed theme packages; `None` without an OS data
    /// directory. Theme commands run here, not on the vault session.
    pub(crate) themes: Option<crate::themes::ThemeStore>,
    /// Vault profiles store (FEUX-0003 X06): inert TOML documents under
    /// `<vault>/.flavite/profiles/`. Profiles are NOT live-linked; they are
    /// explicitly applied through the settings funnel.
    pub(crate) profiles: crate::profiles::ProfilesStore,
    /// Vault-relative user state (graph pins; W07/TD-11) behind the `Fs`.
    pub(crate) vault_user_state: flavite_vault::user_state::VaultUserStateStore,
    /// One graph base service per vault (W07/TD-12): the only graph-path
    /// owner of an index read handle.
    pub(crate) graph: Arc<crate::graph_service::GraphService>,
    /// Monotonic sequence for the reserved catalog context (RFC-0004 D9):
    /// every `submit_catalog` ticket supersedes the previous pending one.
    pub(crate) catalog_sequence: AtomicU64,
    /// RFC-0005 S1: the watch half of the writer-side generation broadcast,
    /// held for the graph service's S5 event loop. Stored here so test
    /// seams that recreate the service (`set_graph_db_path_for_test`)
    /// rewire the same watch.
    pub(crate) generation_watch: Option<Arc<flavite_index::GenerationWatch>>,
    /// Vault settings store (RFC-0007 S2): CAS storage for the v2 settings document.
    pub(crate) settings_store: crate::settings_store::SettingsStore,
}

/// A revisioned read view of a buffer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferView {
    /// Buffer ID.
    pub buffer_id: u64,
    /// Buffer revision.
    pub revision: u64,
    /// The text content.
    pub text: String,
    /// The base hash.
    pub base_hash: Vec<u8>,
    /// Current state.
    pub state: flavite_buffer::state::BufferState,
    /// Vault-relative path used by save and close commands.
    pub path: PathBuf,
    /// Authoritative save-format descriptor of this revision (§6.10).
    pub source_format: flavite_encoding::SourceFormat,
}

/// In-process immutable revision shared by all views of one Session buffer.
#[derive(Debug, Clone)]
pub struct SharedBufferView {
    /// Buffer ID.
    pub buffer_id: u64,
    /// Buffer revision.
    pub revision: u64,
    /// Shared normalized text as an immutable chunk-tree root. Consumers
    /// slice or materialize on their own side of the channel boundary —
    /// never on the session's keystroke path (RFC-0011 D-10/D-11).
    pub text: flavite_buffer::chunks::DocumentText,
    /// Base hash.
    pub base_hash: Vec<u8>,
    /// Typed canonical buffer state.
    pub state: flavite_buffer::state::BufferState,
    /// Vault-relative path.
    pub path: PathBuf,
    /// Authoritative save-format descriptor of this revision (§6.10).
    pub source_format: flavite_encoding::SourceFormat,
    /// Single-edit changed-range hint, session-computed (RFC-0008 D1/D9):
    /// never crosses the JSON command surface, never client-supplied.
    /// `None` for external reloads, merges, journal patches, first open,
    /// and multi-op batches.
    pub last_edit: Option<flavite_syntax::EditRange>,
}

/// Result of a query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResult {
    /// Note references matching the query.
    pub notes: Vec<NoteResult>,
    /// Epoch.
    pub epoch: u64,
    /// Generation.
    pub generation: u64,
    /// Whether there are more results.
    pub has_more: bool,
}

/// A note in query results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteResult {
    /// Note ID.
    pub note_id: i64,
    /// Path.
    pub path: String,
    /// Title.
    pub title: String,
    /// Bounded saved-content excerpt around the first matched term (W10);
    /// empty for structural-only results. Dirty edits are absent by design.
    #[serde(default)]
    pub excerpt: String,
}

/// Errors for Flavite operations.
#[derive(Debug, Error)]
pub enum FlaviteError {
    /// The vault is already open.
    #[error("Vault already open")]
    AlreadyOpen,

    /// Invalid command arguments.
    #[error("Invalid arguments: {0}")]
    InvalidArgs(String),

    /// Command registration failed.
    #[error("command registration failed: {0}")]
    Registration(String),

    /// Unknown command.
    #[error("Unknown command: {0}")]
    UnknownCommand(String),

    /// Feature not yet implemented.
    #[error("Not implemented: {0}")]
    NotImplemented(String),

    /// The requested revision is no longer current.
    #[error("stale buffer view: expected revision {expected}, current revision is {actual}")]
    StaleBufferView { expected: u64, actual: u64 },

    /// The buffer identity is no longer open in this Session.
    #[error("buffer {0} is not open")]
    BufferNotFound(u64),

    /// The Session buffer manager lock was poisoned.
    #[error("buffer manager lock is poisoned")]
    BufferManagerPoisoned,

    /// The vault settings document could not be read or written.
    #[error("Settings error: {0}")]
    Settings(#[from] crate::settings_store::SettingsStoreError),

    /// Indexed lookup failed.
    #[error("Index error: {0}")]
    IndexError(String),

    /// A text predicate reached the structural-only query endpoint (§6.1).
    #[error(
        "text predicates are not supported on the structural query endpoint; use the search session endpoint"
    )]
    UnsupportedTextPredicate,

    /// A search session command failed (RFC-0006 S06).
    #[error("Search session error: {0}")]
    SearchSession(#[from] crate::search_sessions::SearchSessionError),

    /// Vault operation could not be submitted.
    #[error("Vault operation failed: {0}")]
    SessionOperation(String),

    /// A consumer attempted an API operation without its declared capability.
    #[error("missing capability: {0}")]
    CapabilityDenied(&'static str),

    /// Session error.
    #[error("Session error: {0}")]
    SessionError(#[from] SessionError),

    /// Vault open error.
    #[error("Vault open error: {0}")]
    VaultOpenError(String),
    /// Device-local user state failed (W06).
    #[error("User state error: {0}")]
    UserState(#[from] flavite_vault::user_state::UserStateError),

    /// Device-local theme storage failed.
    #[error("Theme store error: {0}")]
    ThemeStore(String),

    /// Profiles store error (FEUX-0003 X06).
    #[error("Profiles store error: {0}")]
    ProfilesError(String),

    /// Profile parse error (FEUX-0003 X06).
    #[error("Profile parse error: {0}")]
    ProfilesParseError(String),

    /// Profile schema is newer than supported (FEUX-0003 X06).
    #[error("Profile schema version is newer than supported")]
    ProfilesSchemaNewer,

    /// Settings write error (FEUX-0003 X06).
    #[error("Settings write error: {0}")]
    SettingsWriteError(String),

    /// JSON serialization error.
    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),
    /// SQLite read failed.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Session module re-export for convenience.
pub mod session {
    pub use flavite_vault::session::{
        CommandResult, ConflictResolution, OpenPolicy, SessionCommand, SessionError, SessionResult,
    };
}

/// Host-facing channel payloads for iced subscriptions and CLI adapters.
pub mod channels {
    pub use flavite_buffer::manager::NoteRef;
    pub use flavite_vault::channels::{Notice, Pulse, RenameTier};
}

/// Result of applying a profile (FEUX-0003 X06).
#[derive(Debug, Clone)]
pub struct ApplyProfileResult {
    /// Number of settings changed.
    pub changed: usize,
    /// Number of settings requiring restart.
    pub restart_pending: usize,
    /// Warnings from the apply operation (unknown keys, invalid values, etc.).
    pub warnings: Vec<String>,
}

/// Terminal completion for an asynchronous public command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OperationCompletion {
    /// Public invocation ID returned by `execute` when the command was pending.
    pub request_id: RequestId,
    /// Structured terminal result.
    pub result: ExecutionResult,
}

/// Read-only status reported by `flavite info` and diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultInfo {
    /// Indexed Markdown note count.
    pub note_count: u64,
    /// Index epoch.
    pub epoch: u64,
    /// Structural index generation.
    pub generation: u64,
    /// Last committed full-text search generation.
    pub tantivy_generation: u64,
    /// Whether filesystem watching was enabled for this open.
    pub watcher_enabled: bool,
    /// Cumulative drift count observed by reconciliation.
    pub drift_found_total: u64,
    /// Cumulative autosave failures observed by the Session host pump.
    pub autosave_failures_total: u64,
    /// Cumulative rename journal items skipped by the actor.
    pub rename_items_skipped_total: u64,
}

#[cfg(test)]
#[path = "../../tests/support/editor_operations.rs"]
mod editor_operations_fixture;

mod accessors;
mod execute;
mod handlers;
mod open;
mod queries;
mod register;
#[cfg(test)]
mod tests;
#[cfg(debug_assertions)]
pub mod turn_budget;

pub(crate) use handlers::{UndoPolicyArg, decode, decode_undo_policy};
