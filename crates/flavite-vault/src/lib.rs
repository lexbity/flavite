// `unsafe_code` is denied crate-wide; the single scoped exception is
// `text_worker::job` (Windows Job Object spawn for the regex helper,
// spec Slice 5), which carries its own allow + SAFETY comments.
#![deny(unsafe_code)]

//! Tier 1 — durability-critical. Headless `Session` owning `BufferManager`
//! and pending operations; `VaultActor` (watcher, write tokens, journal,
//! history); `IndexActor` (sole SQLite + tantivy writer, read pool);
//! `ParsePool` (§4.1, §4.2, §4.5, D3, D6, D9). Reconcile filesystem
//! observations run on one joined worker; only the actor applies them to the
//! index, with per-path save watermarks guarding against stale scan results.

pub mod actor;
pub mod autosave;
pub mod channels;
pub mod coalesce;
pub mod editor_receipts;
pub mod encoding;
pub mod glob;
pub mod history;
pub mod identity;
// Second scoped unsafe exception: the Windows named-pipe focus IPC in
// `instance` (spec Slice 5 pull-forward of D-8; Slice 6 owns the rest).
#[allow(unsafe_code)]
pub mod instance;
pub mod journal;
pub mod link;
pub mod merge;
pub mod open;
pub mod operation_key;
pub mod private_state;
pub mod properties;
pub mod reconcile_worker;
pub mod rename;
pub mod replace;
pub mod save;
pub mod search_capture;
pub mod session;
pub mod source_leases;
pub mod sync;
pub mod text_edit;
pub mod text_select;
pub mod text_worker;
pub mod tokens;
pub mod types;
pub mod user_state;

// Re-export key types for convenience.
pub use actor::{
    EventSource, VaultActor, VaultActorBuilder, VaultActorError, VaultActorEvent, VaultActorHandle,
    VaultActorMsg, VaultActorResp, event_source_channel,
};
pub use channels::{
    ChannelSet, Notice, NoticeChannel, NoticeKey, NoticeKind, Pulse, PulseChannel, RenameTier,
};
pub use coalesce::{
    Clock, CoalescerConfig, CoalescerEvent, EventBatch, EventCoalescer, VaultWatcher, WatcherEvent,
};
pub use history::{HistoryError, HistoryReason, HistoryStore, SnapshotRef};
pub use identity::{
    IdentityError, IdentityManager, IdentityResult, RegistryEntry, compute_root_key,
    ensure_flavite_dir,
};
pub use instance::{FocusIpc, InstanceError, InstanceManager, InstanceResult, is_instance_running};
pub use journal::executor::{FilePatch, JournalExecutor, RecoveryReport};
pub use journal::manifest::{
    JournalManifest, MANIFEST_VERSION, TransactionItem, TransactionItemKind, TransactionItemState,
    TransactionPhase, TransactionState,
};
pub use merge::{MergeConflict, MergeResult, three_way_merge};
pub use open::{OpenVaultError, OpenVaultResult, Vault, vault_exists};
pub use rename::{
    AttachmentRename, AttachmentRenameConfig, AttachmentRenameManager, AttachmentRenameResult,
    DuplicateIdInfo, DuplicateIdManager, DuplicateIdResolution, EmbedCountProvider,
    RenameCandidate, RenameInference, RenameInferenceConfig, RenameInferenceResult, RenamePlan,
    RenamePlanItem, RenamePlanResult, RenamePlanner, RenameValidationError, can_use_t2_identity,
    should_auto_rewrite_links, should_carry_identity, should_rewrite_embeds,
};
pub use save::{
    DiskPrecondition, DurabilityOutcome, SaveFailure, SaveFailureStage, SaveReceipt, SaveRequest,
    save,
};
pub use session::{
    CommandResult, ConflictResolution, OpenPolicy, Session, SessionBuilder, SessionCommand,
    SessionError, SessionEvent, SessionResult,
};
pub use sync::{MutexExt, RwLockExt};
pub use tokens::{TokenGuard, WriteToken, WriteTokenManager};
pub use types::{
    AtomicVersion, ChangeKind, Epoch, Generation, ReconcileMode, ReconcileScope, ReconcileSummary,
    RenameStrategy, VaultConfig, VaultRef, Version,
};
