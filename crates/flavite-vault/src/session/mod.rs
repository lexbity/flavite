//! Session — the headless core that owns BufferManager (§4.2, §4.5, D7, D14).
//!
//! The Session is the single authority for document state in a vault.
//! It owns:
//! - BufferManager (one buffer per open note)
//! - Pending operations ledger
//! - Worker handles
//!
//! All document mutations execute as session commands and apply EditOps
//! through its BufferManager. Widgets receive read-only views.

use crate::actor::VaultActorHandle;
use crate::channels::{NoticeChannel, PulseChannel};
use crate::encoding::{CHOICE_REQUIRED_CODE, ChoiceReason, EncodingHintsState, Resolution};
use crate::replace::store::OpStoreIo;
use crate::save::{DiskPrecondition, DurabilityOutcome, SaveFailureStage, SaveRequest};
use crate::sync::MutexExt;
use crate::sync::WAIT_TICK;
use crate::types::{
    Epoch, Generation, ReconcileMode, ReconcileScope, ReconcileSummary, RenameStrategy,
    VaultConfig, VaultIdentity,
};
use flavite_buffer::chunks::DocumentText;
use flavite_buffer::manager::{BufferManager, BufferStateChanged};
use flavite_buffer::recovery::{RecoveryConfig, RecoveryWriter, StagedRecovery};
use flavite_buffer::revision::{BaseHash, BufferId, Revision};
use flavite_buffer::undo::EditOp;
use flavite_encoding::DecodePolicy;
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

fn located_patch(
    text: &str,
    target_key: &str,
    old_stem: &str,
    new_stem: &str,
) -> Result<Vec<EditOp>, String> {
    let snapshot = flavite_syntax::text::TextSnapshot::new(text.as_bytes());
    let snapshot = snapshot.map_err(|error| error.to_string())?;
    let mut edits = Vec::new();
    for scanned in flavite_syntax::scanner::scan_inline(&snapshot, 0..snapshot.text().len()) {
        let Some(payload) = scanned.payload else {
            continue;
        };
        let folded_target = flavite_syntax::text::fold_key(&payload.target_raw);
        let suffixed = folded_target.strip_prefix("id:").unwrap_or(&folded_target);
        let basename_stem = folded_target
            .rsplit('/')
            .next()
            .unwrap_or(&folded_target)
            .rsplit_once('.')
            .map_or_else(
                || folded_target.rsplit('/').next().unwrap_or(&folded_target),
                |(stem, _)| stem,
            );
        if folded_target != target_key
            && folded_target != format!("{target_key}.md")
            && !folded_target.ends_with(&format!("/{target_key}"))
            && !folded_target.ends_with(&format!("/{target_key}.md"))
            && basename_stem != target_key
            && suffixed != target_key
        {
            continue;
        }
        let start = scanned.span.start.0;
        let end = scanned.span.end.0;
        let raw = &snapshot.text()[start..end];
        let relative = raw
            .find(&payload.target_raw)
            .ok_or_else(|| "scanner target span is inconsistent".to_owned())?;
        let target_start = start + relative;
        let stem_offset = payload
            .target_raw
            .find(old_stem)
            .ok_or_else(|| "link-absent".to_owned())?;
        edits.push(EditOp::new(
            flavite_syntax::text::Span::new(
                flavite_syntax::text::TextByte(target_start + stem_offset),
                flavite_syntax::text::TextByte(target_start + stem_offset + old_stem.len()),
            ),
            new_stem.to_owned(),
        ));
    }
    Ok(edits)
}
use thiserror::Error;
use uuid::Uuid;

const MAX_PENDING_SAVE_OPERATIONS: usize = 4096;
/// RFC-0006 §6.9: at most 64 unconsumed replacement plans; a 30-second TTL.
const MAX_UNCONSUMED_TEXT_PLANS: usize = 64;
const TEXT_PLAN_TTL: Duration = Duration::from_secs(30);
/// Consumed results are replayable for 10 minutes; at most 2,048 retained.
const TEXT_PLAN_RESULT_TTL: Duration = Duration::from_secs(600);
const MAX_RETAINED_TEXT_RESULTS: usize = 2_048;
const TEXT_PREPARE_WORKERS: usize = 2;
/// NFR-10: at most this many queued text prepare/find admissions before
/// new admissions are refused with an explicit Busy (never unbounded).
const TEXT_QUEUE_MAX: usize = 16;
/// RFC-0006 S07: bounded vault source-find/preview workers (NFR-10:
/// replacement preparation workers 2).
const REPLACE_PREPARE_WORKERS: usize = 2;
/// NFR-10: queued replace admissions before explicit Busy.
const REPLACE_QUEUE_MAX: usize = 16;
/// S07: at most this many live source-finder sessions.
const MAX_LIVE_FINDERS: usize = 4;
/// S07: at most this many live sealed previews (plus NFR-10: two live
/// previews per vault).
const MAX_LIVE_PREVIEWS: usize = 2;
/// Per-buffer journal memo cap (C1). Entries are keyed `(txn_id, item_id)`
/// inside the buffer's own memo: total memo memory is bounded by
/// `open_buffers × JOURNAL_MEMO_CAP × entry`, roughly ≤ 800 KiB per open
/// buffer (NFR-1) instead of the unbounded process-lifetime growth of the
/// former global maps. Eviction is FIFO by insertion order; a replayed
/// patch after eviction re-derives safely through the actor's revision
/// guard (proven by the S5 replay test).
const JOURNAL_MEMO_CAP: usize = 4096;

/// Bounded pending cold opens (RFC-0003 §12.1: pending opens ≤128).
const MAX_PENDING_OPEN_NOTES: usize = 128;
/// Concurrent cold-open read flights (RFC-0003 §12.1).
const OPEN_READ_WORKERS: usize = 4;

/// Whether a cold open may create the note when it is absent.
///
/// `ExistingOnly` renders missing notes as recoverable missing states;
/// `CreateIfMissing` keeps the established absent-file creation guard
/// (RFC-0003 §8.3). The policy cannot be inferred from a display title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenPolicy {
    /// Open the note; when the file is absent, open an empty buffer that is
    /// recorded in the absent-file creation guard and created on first save.
    #[default]
    CreateIfMissing,
    /// Open only when the file exists; otherwise the open fails.
    ExistingOnly,
    /// Explicit creation (W10): fail when the file already exists; otherwise
    /// create the empty file on disk through the vault actor and open it.
    /// Unlike [`OpenPolicy::CreateIfMissing`], the file exists immediately,
    /// so links and the index can resolve it without a save.
    CreateNew,
}

#[derive(Debug)]
struct SaveFlight {
    request: SaveRequest,
    response: crossbeam::channel::Receiver<crate::actor::VaultActorResp>,
    queued: Option<SaveRequest>,
}

/// One coalesced cold-open flight keyed by native path. Every admitted
/// caller records its request id and receives its own terminal result.
#[derive(Debug, Default)]
struct OpenFlight {
    request_ids: Vec<u64>,
}

/// A read job handed to the bounded open-worker pool. The blocking
/// `actor.read_file` and the recovery lookup run on the worker, never
/// under the Session driving turn.
#[derive(Debug)]
struct OpenJob {
    path: PathBuf,
    policy: OpenPolicy,
    note_key: Vec<u8>,
}

/// A completed read, awaiting installation on a short Session turn.
#[derive(Debug)]
struct OpenRead {
    path: PathBuf,
    policy: OpenPolicy,
    outcome: Result<Option<Vec<u8>>, String>,
    recovery: Option<flavite_buffer::recovery::RecoveryFile>,
}

/// Terminal result for an admitted asynchronous Session operation.
#[derive(Debug, Clone)]
pub struct OperationCompletion {
    /// Request ID returned by the initial Pending result.
    pub request_id: u64,
    /// The operation's terminal result.
    pub result: SessionResult,
}

/// Immutable revisioned buffer data exposed by Session to API hosts.
#[derive(Debug, Clone)]
pub struct BufferSnapshot {
    pub buffer_id: BufferId,
    pub revision: Revision,
    pub text: String,
    pub base_hash: Option<[u8; 32]>,
    pub state: flavite_buffer::state::BufferState,
    pub path: PathBuf,
}

/// Small source identity used to reject obsolete graph publications.
pub type GraphBufferStamp = (
    BufferId,
    Revision,
    PathBuf,
    flavite_buffer::state::BufferState,
    Option<[u8; 32]>,
);

/// Writer-side broadcast of buffer-stamp transitions (RFC-0005 §5.1/S6).
///
/// The sending half, owned by [`Session`] and installed into the buffer
/// manager (whose mutation choke points are the audit list from S5's
/// stamp-version inventory: revision bump, state dirty/clean, path change,
/// base-hash change, open/close). Lossy by design — `bounded(1)`,
/// `try_send`, drop-on-full, latest-wins coalescing, exactly the
/// [`flavite_index::GenerationSignal`] discipline (§4.2): a wake carries no
/// data, only "a stamp-relevant transition happened"; consumers re-read
/// [`Session::graph_buffer_stamp`] / the stamp version themselves and the
/// graph service applies its trailing-edge debounce policy (§4.4). The
/// manager keeps a sender clone, so the channel stays connected for the
/// session's lifetime; sends into a watch-less consumer are harmless drops.
#[derive(Clone, Debug)]
pub struct BufferSignal {
    tx: crossbeam::channel::Sender<()>,
}

/// The receiving half of a [`BufferSignal`]. One logical consumer (the
/// graph service; its restart attempts hand the receiver along, never
/// running two simultaneously). Test spies may take the watch — then the
/// service runs on its inert stub and converges via the sweep.
#[derive(Clone, Debug)]
pub struct BufferWatch {
    rx: crossbeam::channel::Receiver<()>,
}

impl BufferSignal {
    /// Queue capacity one: latest-wins coalescing (§4.2) — the graph never
    /// wants a backlog of keystroke pulses, only "something changed, and
    /// the newest stamp is what the rebuild will read".
    const QUEUE: usize = 1;

    /// Create a connected sender/watch pair.
    #[must_use]
    pub fn new() -> (Self, BufferWatch) {
        let (tx, rx) = crossbeam::channel::bounded(Self::QUEUE);
        (Self { tx }, BufferWatch { rx })
    }

    /// The sending-end clone for the buffer manager's choke points.
    #[must_use]
    pub fn notifier(&self) -> crossbeam::channel::Sender<()> {
        self.tx.clone()
    }

    /// Advertise a stamp-relevant transition. Never blocks, never errors:
    /// a full slot means a wake is already pending (coalescing), a gone
    /// receiver means no consumer (§4.10 — a send into a dead watch is a
    /// harmless drop).
    pub fn notify(&self) {
        let _ = self.tx.try_send(());
    }
}

impl Default for BufferSignal {
    fn default() -> Self {
        Self::new().0
    }
}

impl BufferWatch {
    /// The receiver handle the graph service multiplexes in its wake
    /// select. Cloneable — but only one consumer may actively recv at a
    /// time (a bounded channel dispatches each wake to one receiver).
    #[must_use]
    pub fn receiver(&self) -> crossbeam::channel::Receiver<()> {
        self.rx.clone()
    }

    /// Wait up to `timeout` for a wake (`None` on timeout). Test-spy side.
    #[must_use]
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<()> {
        self.rx.recv_timeout(timeout).ok()
    }
}

/// Immutable shared snapshot for multiple views of the same buffer revision.
#[derive(Debug, Clone)]
pub struct SharedBufferSnapshot {
    pub buffer_id: BufferId,
    pub revision: Revision,
    /// The document bytes, held as an immutable chunk-tree root. Text is
    /// never materialized in the session's interactive path: consumers
    /// slice or materialize on their own threads (RFC-0011 D-10/D-11).
    pub text: DocumentText,
    pub base_hash: Option<[u8; 32]>,
    pub state: flavite_buffer::state::BufferState,
    pub path: PathBuf,
    /// Authoritative save-format descriptor of this revision (§6.10).
    pub source_format: flavite_encoding::SourceFormat,
    /// Single-edit changed-range hint (RFC-0008 D1/S7), computed from the
    /// applied transition and frozen with this revision. `None` for
    /// external reloads, merges, journal patches, first open, and multi-op
    /// batches.
    pub last_edit: Option<flavite_syntax::EditRange>,
}

/// Compute the single-edit changed-range hint from a transition's ops
/// (RFC-0008 D1/S7): exactly one op yields a hint; multi-op batches
/// (replace-all, task toggles) yield `None`.
fn last_edit_hint(ops: &[flavite_buffer::undo::EditOp]) -> Option<flavite_syntax::EditRange> {
    let op = ops.first()?;
    if ops.len() != 1 {
        return None;
    }
    Some(flavite_syntax::EditRange {
        start: op.range.start.0,
        old_end: op.range.end.0,
        new_end: op.range.start.0 + op.replacement.len(),
    })
}

/// Publish an O(1) immutable text root for a buffer transition (RFC-0011
/// D-11/FR-8): typing, undo, redo, restore, merge, recovery, external
/// reload, journal patch, and structure-neutral ops all land here. The
/// slot is revision-keyed; readers clone the `DocumentText` (an `Arc`
/// clone) without materializing, so the keystroke critical section never
/// copies the document.
///
/// Caller MUST hold the buffer-manager lock for `buffer` (the normal
/// transition shape); the snapshot-cache mutex is taken here only.
impl Session {
    fn publish_shared_text(
        &self,
        buffer: &flavite_buffer::state::Buffer,
        hint: Option<flavite_syntax::EditRange>,
    ) {
        let revision = buffer.revision();
        let text = buffer.model().document_text();
        let mut cache = self.shared_snapshots.lock_recovering();
        cache.insert(buffer.buffer_id(), (revision, text, hint));
    }

    /// Publish using the model's own transition-ops hint (undo/redo/
    /// restore populate `last_transition_ops`; other transitions yield
    /// `None` there, which is their documented hint).
    fn publish_shared_text_from_model(&self, buffer: &flavite_buffer::state::Buffer) {
        let hint = last_edit_hint(buffer.model().last_transition_ops());
        self.publish_shared_text(buffer, hint);
    }
}

/// Failure while acquiring an immutable buffer snapshot.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum BufferSnapshotError {
    #[error("buffer {0} is not open")]
    NotFound(u64),
    #[error("stale revision: expected {expected}, current {actual}")]
    Stale { expected: u64, actual: u64 },
}

/// Revision-keyed shared snapshot cache: per open buffer, the latest
/// (revision, text root, last-edit hint) triple (RFC-0008 D1/S7,
/// RFC-0011 D-11). The text is held as an immutable chunk-tree root;
/// publication is an O(1) `Arc` clone on every transition, and readers
/// slice or materialize on their own threads — never under the manager
/// or driving-turn locks.
type SharedSnapshotCache = HashMap<
    BufferId,
    (
        Revision,
        flavite_buffer::chunks::DocumentText,
        Option<flavite_syntax::EditRange>,
    ),
>;

/// A correlated D9 rename flight: source, destination, and the rename
/// worker's reply channel.
type RenameFlight = (
    PathBuf,
    PathBuf,
    crossbeam::channel::Receiver<crate::actor::VaultActorResp>,
);

/// Per-buffer journal memo (C1). Lives exactly as long as the buffer:
/// created on first tracked journal interaction, removed by `close_note`,
/// FIFO-capped at `JOURNAL_MEMO_CAP` keys as a safety net.
#[derive(Debug, Default)]
struct BufferJournalMemo {
    /// Outcome of each journaled patch already applied to this buffer.
    applied: HashMap<(String, u64), Result<u64, String>>,
    /// Insertion order of keys held by either substructure below. One
    /// deque orders both: FIFO eviction of the front key removes it from
    /// whichever substructure still holds it, so `cancelled` retention is
    /// bounded too and never outlives the buffer (FR-3).
    order: VecDeque<(String, u64)>,
    /// Journal items cancelled by undo on this buffer (redo must refuse).
    cancelled: HashSet<(String, u64)>,
}

impl BufferJournalMemo {
    /// Make room for one fresh key: evict oldest-first until under the cap.
    fn make_room(&mut self) {
        while self.order.len() >= JOURNAL_MEMO_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.applied.remove(&oldest);
            self.cancelled.remove(&oldest);
        }
    }

    /// Record a patch outcome for this buffer. Updating a key that already
    /// has a slot keeps the slot (no re-ordering, no growth).
    fn memoize_applied(&mut self, key: (String, u64), result: Result<u64, String>) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.applied.entry(key.clone())
        {
            *entry.get_mut() = result;
            return;
        }
        if !self.cancelled.contains(&key) {
            self.make_room();
            self.order.push_back(key.clone());
        }
        self.applied.insert(key, result);
    }

    /// Record an undo-driven cancel for this buffer (redo refuses).
    fn memoize_cancelled(&mut self, key: (String, u64)) {
        if self.cancelled.contains(&key) {
            return;
        }
        if !self.applied.contains_key(&key) {
            self.make_room();
            self.order.push_back(key.clone());
        }
        self.cancelled.insert(key);
    }
}

/// Downcast a panic payload through the `&str` / `String` chain with a
/// debug-format backstop, for containment logging and events.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        format!("{payload:?}")
    }
}

// Thread-local accumulator for buffer-manager lock waits on the session turn
// (RFC-0011 S7 instrumentation). `Session::execute` resets it before the
// turn body and records the sum onto the `edit.lock_wait` span as the
// `buffer_manager_wait` field. No allocation, no behavioral change.
thread_local! {
    static BUFFER_MANAGER_WAIT_US: std::cell::Cell<u128> =
        const { std::cell::Cell::new(0) };
}

/// The Session itself.
///
/// This is the headless core that owns BufferManager and coordinates
/// all document operations.
#[derive(Debug)]
pub struct Session {
    /// Serializes every command transition and worker reply application.
    driving_turn: Mutex<()>,
    pub(crate) structure_worker: crate::properties::StructureWorker,
    /// Vault identity.
    identity: VaultIdentity,
    /// Vault actor handle.
    actor: VaultActorHandle,
    /// Lossless watcher observations from VaultActor, applied on Session's
    /// driving thread so buffers remain single-owner state.
    actor_events: crossbeam::channel::Receiver<crate::actor::VaultActorEvent>,
    actor_buffer_patches: crossbeam::channel::Receiver<crate::actor::ApplyBufferPatchRequest>,
    /// Session-level observations retained until the host drains them.
    session_events: Mutex<VecDeque<SessionEvent>>,
    /// Idle-save deadline state, keyed by the authoritative buffer path.
    last_edit: Mutex<HashMap<PathBuf, std::time::Instant>>,
    /// Prevent repeated autosave admission for an unchanged failed revision.
    autosave_attempted: Mutex<HashMap<PathBuf, Revision>>,
    autosave_idle_interval: Duration,
    rename_strategy: RenameStrategy,
    /// Buffer manager.
    buffer_manager: Arc<Mutex<BufferManager>>,
    /// RFC-0005 S5: monotonic graph-stamp version shared with the buffer
    /// manager (bumped at every stamp-relevant transition). The graph
    /// service's wake loop compares it against its last pump — a lock-free,
    /// allocation-free "buffer stamp unchanged" check (FR-3).
    graph_stamp_version: Arc<AtomicU64>,
    /// RFC-0005 S6: the buffer-transition watch (§5.1). Session constructs
    /// the pair — the sending end lives in the buffer manager's audited
    /// choke points — and hands the receiving end to the graph service's
    /// wake select via [`Self::graph_buffer_watch`].
    buffer_watch: BufferWatch,
    /// Latest immutable text snapshot per open buffer. Views/workers retain
    /// older revisions through Arc while the cache itself remains bounded to
    /// one revision per buffer.
    /// Revision-keyed shared text cache, plus the single-edit changed-range
    /// hint (`last_edit`, RFC-0008 D1/S7) frozen with the revision it
    /// describes. `None` for external reloads, merges, journal patches,
    /// first open, and multi-op batches.
    shared_snapshots: Mutex<SharedSnapshotCache>,
    /// Autosave failures observed by the host pump.
    autosave_failures_total: AtomicU64,
    /// Save requests admitted by autosave, so asynchronous failures are counted too.
    autosave_requests: Mutex<HashSet<u64>>,
    /// Autosave staging (RFC-0011 S7): the pump captures O(1) staged
    /// snapshots under the turn and a dedicated worker materializes/encodes
    /// them off the turn. The UI pump never serializes a document.
    autosave_jobs: Option<crossbeam::channel::Sender<crate::autosave::StagedAutosave>>,
    /// Completed off-turn serializations, drained by the host pump.
    autosave_results: crossbeam::channel::Receiver<crate::autosave::AutosaveWork>,
    /// The autosave worker's join handle.
    autosave_worker: Option<std::thread::JoinHandle<()>>,
    /// Paths that were absent when opened; creation uses an absent-file guard.
    absent_on_open: Arc<Mutex<HashSet<PathBuf>>>,
    /// Dirty-buffer recovery checkpoints. The host schedules `recovery_tick`
    /// using the configured buffer recovery interval.
    recovery_writer: Option<Arc<Mutex<RecoveryWriter>>>,
    /// Background recovery checkpoint driver owned by this Session.
    recovery_worker: Option<std::thread::JoinHandle<()>>,
    recovery_stop: Arc<std::sync::atomic::AtomicBool>,
    /// Request ID counter.
    request_counter: AtomicU64,
    /// Contained panics across this Session's turn entry points (`execute`,
    /// `pump`). Atomic so hosts can read the operator ground truth without
    /// locks (NFR-5).
    panics_total: AtomicU64,
    /// Poison-recovering lock acquisitions, mirrored (monotonic max) from
    /// `sync::POISON_RECOVERIES` at `drain_events` time. Advisory mirror;
    /// the counter stays the single observability surface across crates.
    poison_recoveries_total: AtomicU64,
    /// One active save and at most one coalesced successor per buffer.
    save_flights: Mutex<HashMap<u64, SaveFlight>>,
    /// Correlated reconcile workers.
    reconcile_flights:
        Mutex<HashMap<u64, crossbeam::channel::Receiver<crate::actor::VaultActorResp>>>,
    /// Correlated D9 rename operations.
    rename_flights: Mutex<HashMap<u64, RenameFlight>>,
    /// Coalesced cold-open flights keyed by native path.
    open_flights: Mutex<HashMap<PathBuf, OpenFlight>>,
    /// Job queue for the bounded open-read worker pool.
    open_jobs: Option<crossbeam::channel::Sender<OpenJob>>,
    /// Completed reads awaiting installation on a Session turn.
    open_results: crossbeam::channel::Receiver<OpenRead>,
    /// Per-buffer journal memos (C1): merged replacement of the former
    /// ownerless global maps. Keyed by
    /// `BufferId` so the memo's lifetime is provably the buffer's —
    /// removed whole by `close_note`, FIFO-capped per buffer at
    /// `JOURNAL_MEMO_CAP`.
    journal_memos: Mutex<HashMap<BufferId, BufferJournalMemo>>,
    /// Lossless terminal results. Admission is bounded by the pending-save cap.
    completions: Mutex<VecDeque<OperationCompletion>>,
    /// Wake edge for the headless wait loops, paired with `completions`
    /// (S6): `record_completion` is the only writer and notifies under no
    /// lock it holds past the push — waiters re-check under the same mutex
    /// they park on, so no wakeup can be lost by construction.
    completions_cv: Condvar,
    /// Pulse channel.
    pulse: PulseChannel,
    /// Notice channel.
    notice: NoticeChannel,
    /// Journal recovery findings waiting for the first host pump.
    recovery_notices: Mutex<VecDeque<&'static str>>,
    /// RFC-0006 §6.10: device-local confirmed source-format hints with their
    /// atomically published immutable view. Open/watch/reconcile workers
    /// acquire the view; confirmations go through the same Session turn.
    encoding_hints: EncodingHintsState,
    /// RFC-0006 S01: core-issued replacement-plan registry (D-06/§6.9).
    /// Unconsumed plans expire after [`TEXT_PLAN_TTL`]; consumed results are
    /// replayable for [`TEXT_PLAN_RESULT_TTL`]; both are reclaimed by the
    /// admission sweep, so long-running sessions never require a restart.
    text_plans: Mutex<HashMap<u128, TextPlanEntry>>,
    text_plan_nonce: u64,
    text_plan_counter: AtomicU64,
    /// Bounded prepare workers' job queue (D-06: preparation runs off the
    /// host turn).
    text_jobs: Option<crossbeam::channel::Sender<TextJob>>,
    /// Queue-depth view for bounded admission (NFR-10). Observes the same
    /// channel the workers pull from; len() counts pending jobs.
    text_queue: Option<crossbeam::channel::Receiver<TextJob>>,
    /// Completed preparations awaiting installation on a Session turn.
    text_results: crossbeam::channel::Receiver<TextOutcomeMessage>,
    /// RFC-0006 S07: bounded vault source-find/preview workers' job queue.
    replace_jobs: Option<crossbeam::channel::Sender<ReplaceJob>>,
    /// Queue-depth view for bounded admission (NFR-10).
    replace_queue: Option<crossbeam::channel::Receiver<ReplaceJob>>,
    /// Completed S07 scans awaiting installation on a Session turn.
    replace_results: crossbeam::channel::Receiver<ReplaceOutcomeMessage>,
    /// RFC-0006 S07: live source-finder sessions (bounded).
    finders: Mutex<HashMap<u128, SourceFinderEntry>>,
    finder_nonce: u64,
    finder_counter: AtomicU64,
    /// RFC-0006 S07: live sealed previews (bounded).
    previews: Mutex<HashMap<u128, PreviewEntry>>,
    preview_nonce: u64,
    preview_counter: AtomicU64,
    /// RFC-0006 S07: request ids of admitted-but-not-installed replace
    /// jobs (so `wait_for_operation` treats them as in-flight).
    pending_replace: Mutex<HashSet<u64>>,
    /// In-flight `text.find`/`text.prepare_replace` request ids (lost on
    /// drain: `wait_for_operation` needs them to stay reported as in
    /// flight until the text worker's completion lands).
    pending_text: Mutex<HashSet<u64>>,
    /// In-flight match-collection cancellation flags keyed by request id
    /// (E-11): `TextCancel` sets the flag, the worker stops (skipping or
    /// polling mid-scan), and the dispatch drops the outcome.
    text_cancels: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    /// RFC-0006 S08: per-note source leases (non-replacing; D-10).
    leases: Arc<crate::source_leases::SourceLeaseRegistry>,
    /// RFC-0006 S08: durable replacement jobs by job id.
    replace_jobs_map: Mutex<HashMap<u128, JobEntry>>,
    /// RFC-0006 S08: one active apply per vault (D-10).
    active_apply: Mutex<Option<u128>>,
    /// Private OS data directory (recovery/operation key store).
    data_dir: Option<PathBuf>,
    /// Semantic link plan store (W05). Plans are process-local capabilities.
    link_plans: std::sync::Arc<Mutex<crate::link::LinkPlanStore>>,
    /// Bounded prepare workers' job queue.
    link_jobs: Option<crossbeam::channel::Sender<LinkJob>>,
    /// Completed prepare results awaiting installation on a Session turn.
    link_results: crossbeam::channel::Receiver<LinkOutcomeMessage>,
    /// RFC-0005 S6: writer-side broadcast of stamp-relevant buffer
    /// transitions (revision bump, state dirty/clean, path change,
    /// base-hash change). `None` when no consumer wired a watch (CLI/
    /// tests): transitions are still counted on `buffer_stamp_version`.
    buffer_signal: Option<BufferSignal>,
    /// Monotonic version of `graph_buffer_stamp()` output (RFC-0005 S5):
    /// incremented on every transition that can change the stamp, so the
    /// graph service can detect "stamp unchanged" without an actor hop.
    /// Advisory: a mutation that does not change the stamp (e.g. a save of
    /// an already-clean buffer) is a harmless false positive — it only
    /// arms a debounce.
    buffer_stamp_version: AtomicU64,
    /// App-wide retained-history byte ceiling across all open buffers
    /// (FEUX-0002 X01 / E-12). Defaults to
    /// `flavite_buffer::budget::APP_WIDE_MAX_HISTORY_BYTES`; settable for
    /// fault/limit tests.
    app_history_budget: AtomicU64,
    /// Editor operation tickets and terminal receipts (FEUX-0002 E-5).
    editor_operations: Mutex<crate::editor_receipts::ReceiptLedger>,
    editor_movements:
        Mutex<HashMap<BufferId, (Revision, Revision, flavite_buffer::history::HistoryMovement)>>,
    editor_views:
        Mutex<HashMap<u128, (BufferId, Revision, crate::editor_receipts::EditorViewStamp)>>,
}

/// One queued semantic-link prepare job (W05).
struct LinkJob {
    request_id: u64,
    request: crate::link::LinkPrepareRequest,
}

/// One finished prepare awaiting installation (W05).
struct LinkOutcomeMessage {
    request_id: u64,
    result: SessionResult,
}

/// One queued replacement-prepare or find job (RFC-0006 S01/S03/D-06). The
/// immutable snapshot text rides as a cheap `Arc` clone; the worker never
/// touches the buffer manager.
struct TextJob {
    request_id: u64,
    text: std::sync::Arc<str>,
    work: TextWork,
    /// Set when the request is cancelled (E-11): the worker skips the job
    /// or stops mid-scan, and the dispatch drops the outcome.
    cancelled: std::sync::Arc<AtomicBool>,
}

/// Which prepare computation a queued job performs.
enum TextWork {
    Prepare(crate::text_edit::ReplaceRequest),
    Find(crate::text_edit::FindRequest),
    /// Replace plan computation (FEUX-0006 E-5): compute-only.
    ReplacePlan(crate::text_edit::ReplacePlanRequest),
    /// Document-wide match collection for `editor.select_matches` /
    /// `editor.split_selection` (FEUX-0002 E-10).
    SelectMatches(crate::text_select::SelectMatchesRequest),
    /// Keep-matching collection for `editor.keep_matching` (FEUX-0006 E-4).
    KeepMatching(crate::text_select::KeepMatchingRequest),
}

/// One finished preparation awaiting registry installation or completion
/// routing.
enum TextOutcomeMessage {
    Prepare {
        request_id: u64,
        buffer_id: BufferId,
        revision: Revision,
        outcome: Result<(Vec<EditOp>, u64, u64), crate::text_edit::PrepareError>,
    },
    Find {
        request_id: u64,
        buffer_id: BufferId,
        revision: Revision,
        outcome: Result<crate::text_edit::FindOutcome, crate::text_edit::PrepareError>,
    },
    ReplacePlan {
        request_id: u64,
        buffer_id: BufferId,
        revision: Revision,
        outcome: Result<crate::text_edit::ReplacePlanOutcome, crate::text_edit::PrepareError>,
    },
    SelectMatches {
        request_id: u64,
        buffer_id: BufferId,
        revision: Revision,
        outcome: Result<crate::text_select::MatchCollectionOutcome, crate::text_edit::PrepareError>,
    },
    KeepMatching {
        request_id: u64,
        buffer_id: BufferId,
        revision: Revision,
        outcome: Result<crate::text_select::KeepMatchingOutcome, crate::text_edit::PrepareError>,
    },
    /// The job was cancelled before (or while) it ran; its outcome is
    /// dropped and no completion is recorded (E-11).
    Cancelled { request_id: u64 },
}

/// One queued vault source-find or replacement-preview job (RFC-0006
/// S07). The worker owns the scan; the Session installs the result.
struct ReplaceJob {
    request_id: u64,
    work: ReplaceWork,
}

/// Which S07/S08 computation a queued job performs.
#[allow(clippy::large_enum_variant)]
enum ReplaceWork {
    Find {
        finder_id: u128,
        request: crate::replace::preview::SourceFindRequest,
    },
    Preview {
        preview_id: u128,
        request: crate::replace::preview::PreviewRequest,
    },
    /// RFC-0006 S08: run one durable apply (or resume) loop.
    Apply {
        job_id: u128,
        ctx: crate::replace::CoordinatorCtx,
        key: crate::replace::OperationKey,
        store: crate::replace::ReplaceStore,
        state: Arc<Mutex<JobState>>,
        cancel: Arc<AtomicBool>,
    },
    /// RFC-0006 S09/D-11: run one guarded Revert action epoch.
    Revert {
        job_id: u128,
        ctx: crate::replace::CoordinatorCtx,
        key: crate::replace::OperationKey,
        store: crate::replace::ReplaceStore,
        state: Arc<Mutex<JobState>>,
        cancel: Arc<AtomicBool>,
    },
}

/// One finished S07 scan / S08 apply awaiting installation.
enum ReplaceOutcomeMessage {
    Find {
        request_id: u64,
        finder_id: u128,
        outcome: Result<
            Box<crate::replace::preview::SourceFindOutcome>,
            crate::replace::preview::PreviewError,
        >,
    },
    Preview {
        request_id: u64,
        preview_id: u128,
        outcome: Result<
            Box<crate::replace::preview::PreviewManifest>,
            crate::replace::preview::PreviewError,
        >,
    },
    ApplyDone {
        request_id: u64,
        job_id: u128,
        phase: crate::replace::JobPhase,
        totals: crate::replace::JobTotals,
    },
    ApplyFailed {
        request_id: u64,
        job_id: u128,
        message: String,
    },
}

/// Which action epoch a job is currently running (RFC-0006 S09/D-11):
/// apply runs the sealed forward replacement; revert restores the sealed
/// before-payloads. The mode is persisted implicitly by the action records
/// in the authenticated log and reconstructed on restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobMode {
    Apply,
    Revert,
}

/// Shared job state (RFC-0006 S08/S09): the worker mutates items; the
/// Session reads phase/totals for status and idempotent receipts.
struct JobState {
    phase: crate::replace::JobPhase,
    mode: JobMode,
    items: Vec<crate::replace::JobItem>,
    totals: crate::replace::JobTotals,
}

impl JobState {
    fn recompute(&mut self) {
        self.totals = crate::replace::JobTotals::from_items(&self.items);
    }
}

/// A live durable replacement job entry (RFC-0006 S08).
struct JobEntry {
    state: Arc<Mutex<JobState>>,
    cancel: Arc<AtomicBool>,
    /// The preview this job applied (freeze identity).
    preview_id: u128,
    selection_revision: u64,
    /// The action-request key of the last admitted command (idempotent
    /// replay within this session returns the same receipt).
    idempotency_key: Option<u128>,
}

impl std::fmt::Debug for JobEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = self.state.lock_recovering().phase;
        f.debug_struct("JobEntry")
            .field("phase", &phase)
            .field("selection_revision", &self.selection_revision)
            .field("cancelled", &self.cancel.load(Ordering::Relaxed))
            .finish()
    }
}

/// A live source-finder session (S07): spool location plus the in-memory
/// per-note index; spans live in the private spool.
#[derive(Debug, Clone)]
struct SourceFinderEntry {
    /// Finder id (128-bit hex on the wire).
    id: u128,
    /// Unix-ms expiry (30-minute total lifetime).
    expires_at_unix_ms: u64,
    /// Frozen scope.
    scope: crate::replace::ScopeVersion,
    /// Scope truncation flag.
    truncated_scope: bool,
    /// Per-note records.
    notes: Vec<crate::replace::preview::FindNoteRecord>,
    /// Typed exclusions.
    exclusions: Vec<crate::replace::NoteExclusion>,
    /// Total scoped notes.
    total_notes: u64,
    /// Exact total matches.
    total_matches: u64,
}

/// A live sealed preview (S07): the manifest is authoritative on disk; the
/// entry caches identity/expiry for access-time checks.
#[derive(Debug)]
struct PreviewEntry {
    /// Unix-ms expiry.
    expires_at_unix_ms: u64,
    /// Cached manifest (loaded once at seal time).
    manifest: Arc<crate::replace::PreviewManifest>,
    /// Currently selected item ids (canonical order; S08 freezes these on
    /// the first Apply).
    selected_ids: Vec<u64>,
    /// Monotonic selection revision counter (S07/D-09).
    selection_revision: u64,
}

/// One core-issued replacement plan (D-06/§6.9). `consumed` records the
/// replayable receipt for the 10-minute retry window.
struct TextPlanEntry {
    ops: Vec<EditOp>,
    match_count: u64,
    options_digest: u64,
    buffer_id: BufferId,
    revision: Revision,
    created: std::time::Instant,
    consumed: Option<(std::time::Instant, SessionResult)>,
}

impl std::fmt::Debug for TextPlanEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The receipt content is never part of diagnostics (§6.7: no
        // note/query text in logs); only presence is reported.
        f.debug_struct("TextPlanEntry")
            .field("match_count", &self.match_count)
            .field("options_digest", &self.options_digest)
            .field("buffer_id", &self.buffer_id)
            .field("revision", &self.revision)
            .field("consumed", &self.consumed.is_some())
            .finish()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.flush_recovery() {
            tracing::error!(error = %error, "failed to flush dirty buffers during session shutdown");
        }
        self.recovery_stop.store(true, Ordering::Release);
        if let Some(worker) = self.recovery_worker.take() {
            let _ = worker.join();
        }
        // Close the autosave job channel: the worker drains the queue, then
        // exits when recv() fails (RFC-0011 S7).
        if let Some(jobs) = self.autosave_jobs.take() {
            drop(jobs);
        }
        if let Some(worker) = self.autosave_worker.take() {
            let _ = worker.join();
        }
    }
}

/// Serialized bytes for a history archive of a buffer's current content.
///
/// History archives draft content, not a disk claim: a strict-ASCII draft
/// holding non-ASCII characters is stored as its decoded UTF-8 layer (its
/// descriptor forbids the encoded form, §6.10), and saving it still fails
/// with `Unencodable` before any file effect.
fn history_bytes(buffer: &flavite_buffer::state::Buffer) -> Vec<u8> {
    buffer
        .model()
        .try_to_source_bytes()
        .unwrap_or_else(|_| buffer.model().decoded_text().into_bytes())
}

pub(crate) fn native_note_key(path: &Path, root: &Path) -> Vec<u8> {
    let relative = path.strip_prefix(root).unwrap_or(path);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        relative.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        relative
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        relative.to_string_lossy().as_bytes().to_vec()
    }
}

mod builder;
mod command;
mod completions;
mod core;
mod history_conflicts;
mod lifecycle;
mod new;
mod open;
mod queries;
mod snapshots;
mod source_replace;
#[cfg(test)]
mod tests;
mod text;

pub use builder::SessionBuilder;
pub use command::{
    CommandResult, ConflictResolution, MatchRow, ReplaceSelection, SessionCommand, SessionError,
    SessionEvent, SessionResult, SourceFindPageData,
};
