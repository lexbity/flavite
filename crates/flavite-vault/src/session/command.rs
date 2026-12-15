use super::*;

/// Commands that can be executed by the Session.
#[derive(Debug, Clone)]
pub enum SessionCommand {
    /// Guarded property/task edit; one standalone Undo transaction.
    EditStructure {
        buffer_id: BufferId,
        revision: Revision,
        edit: crate::properties::StructureEdit,
    },
    /// Open a note.
    OpenNote {
        path: PathBuf,
        policy: OpenPolicy,
    },
    /// Create a new empty note file and open it (W10). The command fails
    /// when the path already exists; creation runs on the open workers and
    /// the actor, never under the driving turn.
    CreateNote {
        path: PathBuf,
    },
    /// Close a note.
    CloseNote {
        path: PathBuf,
        /// Retain a durable recovery snapshot covering the unsaved edits
        /// before the buffer is dropped (W12: close-with-recovery policy).
        retain_recovery: bool,
    },
    /// Apply edits to a note.
    ApplyEdits {
        buffer_id: BufferId,
        revision: Revision,
        ops: Vec<EditOp>,
        /// Undo-unit policy (RFC-0006 D-06): `Isolated` (default) installs
        /// the batch as one boundary unit; the editor's captured typing path
        /// requests `Typing` explicitly.
        undo_policy: flavite_buffer::undo::UndoPolicy,
        /// Validated selection metadata installed in the same edit turn.
        editor: Option<flavite_buffer::history::EditorEdit>,
        /// Mandatory Session-issued activation authority.
        operation: crate::editor_receipts::OperationId,
        /// The indentation unit the planner used (FEUX-0005 E-9); `None`
        /// for operations that do not consume one. Rides the receipt so a
        /// replay carries the identical unit.
        unit: Option<flavite_buffer::indent::Unit>,
    },
    EditingHistory {
        buffer_id: BufferId,
        revision: Revision,
        cursor: Option<flavite_buffer::history::HistoryCursor>,
        limit: usize,
    },
    RestoreEditingState {
        buffer_id: BufferId,
        revision: Revision,
        target: flavite_buffer::history::HistoryTarget,
        operation: crate::editor_receipts::OperationId,
    },
    /// Apply a user-reviewed three-way merge to the exact buffer and disk
    /// versions represented by its preview.
    ApplyMerge {
        path: PathBuf,
        buffer_id: BufferId,
        revision: Revision,
        disk_hash: [u8; 32],
        merged_bytes: Vec<u8>,
    },
    /// Save a note.
    SaveNote {
        path: PathBuf,
    },
    /// Trigger a reconcile.
    Reconcile {
        scope: ReconcileScope,
        mode: ReconcileMode,
    },
    /// Rename a note and journal inbound-link rewrites.
    RenameNote {
        from: PathBuf,
        to: PathBuf,
        strategy: Option<RenameStrategy>,
    },
    /// Undo an edit.
    Undo {
        buffer_id: BufferId,
        revision: Revision,
        operation: crate::editor_receipts::OperationId,
    },
    /// Redo an edit.
    Redo {
        buffer_id: BufferId,
        revision: Revision,
        operation: crate::editor_receipts::OperationId,
    },
    /// Resolve a conflict.
    ResolveConflict {
        path: PathBuf,
        resolution: ConflictResolution,
    },
    /// Restore the recovery snapshot for a note after explicit user choice.
    RestoreRecovery {
        path: PathBuf,
    },
    /// Discard the recovery snapshot for a note after explicit user choice.
    DiscardRecovery {
        path: PathBuf,
    },
    /// Durably checkpoint one dirty buffer's recovery snapshot now and
    /// return a revision-bound receipt (W12).
    FlushRecovery {
        path: PathBuf,
    },
    /// Snapshot the buffer's unsaved edits into local history, drop them,
    /// and reload from disk as one explicit destructive action (W12).
    DiscardEdits {
        path: PathBuf,
    },
    /// Replace an open buffer's content with a local-history snapshot as one
    /// guarded, undoable edit (W10). The note must already be open: restore
    /// never mutates disk and never opens notes implicitly.
    RestoreHistory {
        path: PathBuf,
        buffer_id: BufferId,
        revision: Revision,
        hash: String,
    },
    /// Prepare a semantic link insertion plan (W05; expensive work runs on
    /// a bounded worker, admission happens here under the ingress turn).
    LinkPrepare {
        request: crate::link::LinkPrepareRequest,
        request_id: u64,
    },
    /// Consume a prepared exact occurrence-removal plan.
    LinkRemove {
        intent: crate::link::LinkIntent,
        plan_id: u128,
    },
    /// Commit a prepared semantic link with one guarded edit (W05).
    LinkInsert {
        intent: crate::link::LinkIntent,
        plan_id: u128,
    },
    /// Reopen a note under an explicit source-format interpretation
    /// (RFC-0006 §6.10). Refuses a dirty buffer or a pending save with a
    /// typed action; binds the confirmed hint on success.
    ReopenEncoding {
        path: PathBuf,
        expected_raw_hash: [u8; 32],
        encoding: flavite_encoding::FileEncoding,
        bom: crate::encoding::BomMode,
    },
    /// Convert an open buffer's save format (§6.10): preserves the current
    /// decoded text and its Undo lineage as one isolated boundary; disk is
    /// untouched until the next normal save.
    ConvertEncoding {
        buffer_id: BufferId,
        revision: Revision,
        target: flavite_encoding::SourceFormat,
    },
    /// Prepare a literal replacement plan (RFC-0006 S01/D-05/D-06). The
    /// match/computation work runs on a bounded worker; admission validates
    /// the buffer/revision and reserves a plan slot.
    PrepareReplace {
        request_id: u64,
        request: crate::text_edit::ReplaceRequest,
    },
    /// Find matches in the current buffer (RFC-0006 S03/D-05/FR-2): the
    /// same canonical matcher semantics as replacement, reported as
    /// revision-bound span pages. Literal matches run on a bounded worker;
    /// regex matches run in the isolated helper (D-14). Read-only: no plan,
    /// no mutation, and late completions are correlation-dropped by the
    /// caller when the query, revision or view has moved on.
    FindMatches {
        request_id: u64,
        request: crate::text_edit::FindRequest,
    },
    /// Replace plan computation (FEUX-0006 E-5): compute-only replacement
    /// plan over scope spans, returning per-match ops and totals. Read-only:
    /// no plan registry, no mutation. The parent validates the terminal
    /// proof before returning the result.
    ReplacePlan {
        request_id: u64,
        request: crate::text_edit::ReplacePlanRequest,
    },
    /// Document-wide match collection for match-driven selection (FEUX-0002
    /// E-10): one worker job per collection, read-only.
    SelectMatches {
        request_id: u64,
        request: crate::text_select::SelectMatchesRequest,
    },
    /// Keep-matching collection (FEUX-0006 E-4): filter selections to those
    /// containing at least one match, read-only.
    KeepMatching {
        request_id: u64,
        request: crate::text_select::KeepMatchingRequest,
    },
    /// Cancel one pending match collection (E-11): the worker stops, the
    /// result is dropped, and no completion is recorded.
    TextCancel {
        request_id: u64,
    },
    /// Install one prepared replacement as one isolated Undo unit (D-06).
    /// Consumed plans replay the same result during the retry window.
    ApplyReplace {
        buffer_id: BufferId,
        revision: Revision,
        plan_id: u128,
    },
    /// Start a vault source find (RFC-0006 S07): frozen scope, exact
    /// per-note matching (literal in-process; regex via the isolated
    /// helper, Bulk permits), spans streamed to a private spool. Read-only.
    SourceFindStart {
        request_id: u64,
        request: crate::replace::preview::SourceFindRequest,
    },
    /// One continuation page of an open finder session (S07).
    SourceFindPage {
        finder_id: u128,
        note_index: u64,
        match_offset: u64,
        page_len: usize,
    },
    /// Close a finder session and drop its spool (S07).
    SourceFindClose {
        finder_id: u128,
    },
    /// Prepare and seal a replacement preview (S07/D-09): full scan, exact
    /// serialized outputs, sealed manifest + content-addressed payloads.
    /// Read-only; nothing is applied.
    ReplacePreviewPrepare {
        request_id: u64,
        request: crate::replace::preview::PreviewRequest,
    },
    /// Record a selection revision on a sealed preview (S07). Produces an
    /// immutable selection digest; it never mutates notes.
    ReplaceSelect {
        preview_id: u128,
        selected: ReplaceSelection,
    },
    /// Report a sealed preview's status and totals (S07).
    ReplaceStatus {
        preview_id: u128,
    },
    ReplacePreviewClose {
        preview_id: u128,
    },
    /// Apply a sealed preview under a frozen selection revision
    /// (RFC-0006 S08/D-10). The first Apply freezes the selection; a
    /// different revision is SelectionLocked. `idempotency_key` is a
    /// caller-generated 128-bit key bound to job/selection/digest.
    ReplaceApply {
        request_id: u64,
        preview_id: u128,
        selection_revision: u64,
        idempotency_key: u128,
    },
    /// Stop admission of the next item; an item past its durable intent
    /// point finishes.
    ReplaceCancel {
        job_id: u128,
    },
    /// Explicitly resume a paused/partial/cancelled job (fresh grants are
    /// rechecked per item; untouched items run with unchanged guards).
    ReplaceResume {
        request_id: u64,
        job_id: u128,
        idempotency_key: u128,
    },
    /// Start a guarded Revert action epoch (RFC-0006 S09/D-11): restore the
    /// selected before-payloads of applied items under after-hash/lineage
    /// preconditions. `idempotency_key` is caller-generated and bound to
    /// the job/action.
    ReplaceRevert {
        request_id: u64,
        job_id: u128,
        idempotency_key: u128,
    },
    /// Current job status and totals.
    ReplaceJobStatus {
        job_id: u128,
    },
}

/// Which notes a preview selection names (S07/D-09). Selection is a local
/// revision/digest, not a mutation grant.
#[derive(Debug, Clone)]
pub enum ReplaceSelection {
    /// Select every eligible candidate.
    All,
    /// Select none.
    None,
    /// Select exactly the candidates whose native path (hex) is listed.
    Keys(Vec<String>),
}

/// Conflict resolution strategy.
#[derive(Debug, Clone)]
pub enum ConflictResolution {
    /// Keep the current version (ours).
    KeepMine,
    /// Reload from disk (theirs).
    Reload,
    /// Save as a new file.
    SaveAs { new_path: PathBuf },
    /// Merge the changes.
    Merge,
}

/// Results from Session commands.
#[derive(Debug, Clone)]
pub enum SessionResult {
    /// Command succeeded with data.
    Success(CommandResult),
    /// Command is pending.
    Pending { request_id: u64 },
    /// Operation was not admitted because the lossless completion ledger is full.
    Busy,
    /// Revision precondition did not match the current authoritative buffer.
    StaleRevision {
        buffer_id: BufferId,
        expected: Revision,
        actual: Revision,
    },
    /// An admitted save was replaced by a later request for the same buffer.
    Superseded { request_id: u64, by_request: u64 },
    /// Command failed.
    Error { message: String },
    /// Buffer is in conflict state.
    Conflict { path: PathBuf },
    /// Three-way merge preview. Conflicts are structured data and no markers
    /// are inserted into note content.
    MergeReady {
        path: PathBuf,
        buffer_id: BufferId,
        revision: Revision,
        disk_hash: [u8; 32],
        result: crate::merge::MergeResult,
    },
    /// Action required from user.
    ActionRequired {
        code: &'static str,
        data: Option<String>,
    },
    /// Typed semantic-link rejection with its repair action (W05).
    LinkRejected {
        reason: crate::link::LinkInsertionError,
    },
    /// The retained-history budget was exceeded; refused before any mutation
    /// (FEUX-0002 X01 / E-12). `budget` is the ceiling that was exceeded
    /// (per-buffer 128 MiB, or app-wide 512 MiB when `busiest_buffer` is
    /// set, naming the buffer using the most history).
    HistoryLimitExceeded {
        buffer_id: BufferId,
        needed: u64,
        budget: u64,
        busiest_buffer: Option<BufferId>,
    },
}

/// Data returned from successful commands.
#[derive(Debug, Clone)]
pub enum CommandResult {
    EditingHistory {
        buffer_id: BufferId,
        revision: Revision,
        page: flavite_buffer::history::HistoryPage,
    },
    EditingStateRestored {
        buffer_id: BufferId,
        revision: Revision,
        movement: flavite_buffer::history::HistoryMovement,
    },
    /// An editor interaction closed the current typing group without editing.
    UndoGroupSealed {
        buffer_id: BufferId,
        revision: Revision,
    },
    /// Note was opened.
    NoteOpened {
        buffer_id: BufferId,
        revision: Revision,
    },
    /// A new empty note file was created and opened (W10 explicit creation).
    NoteCreated {
        buffer_id: BufferId,
        revision: Revision,
        path: PathBuf,
    },
    /// Note was closed.
    NoteClosed,
    /// Edits were applied.
    EditsApplied {
        buffer_id: BufferId,
        new_revision: Revision,
        /// Exact movement delta for passive views and the requesting view's
        /// recorded after-set (FEUX-0002 E-13); `None` on non-editor paths.
        movement: Option<flavite_buffer::history::HistoryMovement>,
        /// The canonical after-set as `[id, anchor, head]` triples, when the
        /// activation carried recorded editor metadata.
        after_selections: Option<Vec<[usize; 3]>>,
        /// The indentation unit the planner used (FEUX-0005 E-9). `None`
        /// for operations that do not consume a unit. This is the planner's
        /// unit — never a post-mutation re-detection.
        unit: Option<flavite_buffer::indent::Unit>,
    },
    /// A Session-issued editor operation ticket (FEUX-0002 E-5).
    OperationIssued {
        buffer_id: BufferId,
        operation: crate::editor_receipts::OperationId,
    },
    /// An editor operation was cancelled by the host.
    OperationCancelled {
        buffer_id: BufferId,
        operation: crate::editor_receipts::OperationId,
    },
    /// A selection-only command produced a new canonical set (no history
    /// node, no revision bump). `primary` is the index into `selections`
    /// of the primary member (FEUX-0002 E-4/FR-4): primary identity is
    /// explicit in every set-bearing handoff.
    SelectionsChanged {
        buffer_id: BufferId,
        revision: Revision,
        selections: Vec<[usize; 3]>,
        primary: usize,
    },
    /// The D-11 copy fragments joined with LF in document order (X04); the
    /// host clipboard seam writes this at the effect boundary.
    TextCopied {
        buffer_id: BufferId,
        revision: Revision,
        text: String,
    },
    /// A semantic link plan was prepared (W05).
    LinkPrepared {
        /// The prepared plan exposed to the host.
        prepared: crate::link::PreparedLink,
    },
    /// A semantic link was inserted with one guarded edit (W05).
    LinkInserted {
        /// Source buffer.
        buffer_id: BufferId,
        /// New revision after the insertion.
        new_revision: Revision,
    },
    /// Note was saved.
    NoteSaved {
        /// Buffer instance whose immutable snapshot was saved.
        buffer_id: BufferId,
        /// Revision represented by the saved bytes.
        saved_revision: Revision,
        path: PathBuf,
        hash: Vec<u8>,
        epoch: Epoch,
        generation: Generation,
    },
    /// Reconcile completed.
    ReconcileComplete {
        summary: ReconcileSummary,
    },
    /// A journaled rename and its indexed link patches completed.
    NoteRenamed {
        txn_id: String,
        from: PathBuf,
        to: PathBuf,
    },
    /// Undo was performed.
    UndoPerformed {
        buffer_id: BufferId,
        new_revision: Revision,
        movement: Option<flavite_buffer::history::HistoryMovement>,
    },
    /// Redo was performed.
    RedoPerformed {
        buffer_id: BufferId,
        new_revision: Revision,
        movement: Option<flavite_buffer::history::HistoryMovement>,
    },
    /// Conflict resolved.
    ConflictResolved,
    /// Recovery snapshot restored into the authoritative buffer.
    RecoveryRestored {
        buffer_id: BufferId,
        revision: Revision,
    },
    /// A durable recovery snapshot was written for `buffer_id` covering
    /// `revision` with content hash `hash` (W12 FlushRecovery receipt).
    RecoveryFlushed {
        buffer_id: BufferId,
        revision: Revision,
        hash: BaseHash,
    },
    /// Unsaved edits were snapshotted into local history and reloaded
    /// from disk (W12 explicit discard).
    EditsDiscarded {
        buffer_id: BufferId,
    },
    /// A local-history snapshot replaced the open buffer content as one
    /// guarded, undoable edit (W10). Nothing was written to disk.
    HistoryRestored {
        buffer_id: BufferId,
        new_revision: Revision,
        movement: flavite_buffer::history::HistoryMovement,
    },
    /// A note's bounded local-history listing (W10).
    NoteHistory {
        path: PathBuf,
        entries: Vec<crate::history::HistoryEntry>,
    },
    /// A note was reopened under an explicit source format (§6.10). All
    /// attached views observe the new revision and descriptor.
    EncodingReopened {
        buffer_id: BufferId,
        revision: Revision,
    },
    /// A buffer's save format was converted with one isolated Undo boundary
    /// (§6.10). Text is unchanged; disk is untouched until the next save.
    EncodingConverted {
        buffer_id: BufferId,
        new_revision: Revision,
    },
    /// A literal replacement plan is ready (RFC-0006 S01): core-issued plan
    /// id, exact match count and the preparation TTL.
    ReplacePrepared {
        plan_id: u128,
        match_count: u64,
        expires_in_ms: u64,
    },
    /// A note find page is ready (RFC-0006 S03/D-05): revision-bound
    /// ascending spans over the snapshot the request was admitted at, the
    /// exact match total, and the honest page-cap flag. Read-only — no
    /// mutation authority and no plan slot.
    Found {
        buffer_id: BufferId,
        revision: Revision,
        spans: Vec<(u64, u64)>,
        offset: u64,
        total_matches: u64,
        next_offset: Option<u64>,
        truncated: bool,
    },
    /// A replace plan computation completed (FEUX-0006 E-5): per-match ops
    /// with template expansions, plus totals. Read-only — no mutation.
    ReplacePlan {
        buffer_id: BufferId,
        revision: Revision,
        match_count: u64,
        output_len: u64,
        ops: Vec<(u64, u64, String)>,
    },
    /// A document-wide match collection completed (FEUX-0002 E-10): revision-
    /// bound ascending spans for match-driven selection, the exact match
    /// total, and the exact zero-width hit count. Read-only — no mutation
    /// authority; selection building/refusal belongs to the api layer.
    MatchesCollected {
        buffer_id: BufferId,
        revision: Revision,
        spans: Vec<(u64, u64)>,
        total_matches: u64,
        zero_width_count: u64,
    },
    /// A keep-matching collection completed (FEUX-0006 E-4): indices of
    /// selections to keep and the total match count. Read-only.
    KeepMatchingCollected {
        buffer_id: BufferId,
        revision: Revision,
        selection_indices: Vec<usize>,
        match_count: u64,
    },
    /// A pending match collection was cancelled (FEUX-0002 E-11): its
    /// outcome is dropped and no completion is recorded for it.
    SelectionCollectionCancelled {
        request_id: u64,
    },
    /// A vault source-find session started (RFC-0006 S07): frozen scope,
    /// exact totals, typed exclusions and the first page.
    SourceFindStarted {
        finder_id: u128,
        scope: crate::replace::ScopeVersion,
        truncated_scope: bool,
        total_notes: u64,
        total_matches: u64,
        exclusions: Vec<crate::replace::NoteExclusion>,
        page: SourceFindPageData,
    },
    /// One vault source-find continuation page (S07).
    SourceFindPaged {
        finder_id: u128,
        page: SourceFindPageData,
    },
    /// A source-find session was closed and its spool dropped (S07).
    SourceFindClosed,
    ReplacePreviewClosed,
    /// A replacement preview was sealed (S07/D-09): the plan is ready and
    /// non-applying; selection is a separate command.
    ReplacePreviewSealed {
        preview_id: u128,
        manifest: Arc<crate::replace::PreviewManifest>,
    },
    /// A selection revision was recorded on the sealed plan (S07).
    ReplaceSelected {
        selection_revision: u64,
        selection_digest: String,
    },
    /// The current status of a sealed preview (S07).
    ReplaceStatus {
        preview_id: u128,
        manifest: Arc<crate::replace::PreviewManifest>,
    },
    /// A durable replacement job applied/cancelled/resumed/finished (S08).
    ReplaceJobFinished {
        job_id: u128,
        phase: crate::replace::JobPhase,
        totals: crate::replace::JobTotals,
    },
    /// A durable replacement job was cancelled (S08).
    ReplaceCancelled {
        job_id: u128,
    },
    /// Current durable job status (S08).
    ReplaceJobStatus {
        job_id: u128,
        phase: crate::replace::JobPhase,
        totals: crate::replace::JobTotals,
        selection_revision: u64,
        selected_items: u64,
    },
}

/// One page of a vault source-find session (S07): note/match-ordered,
/// with exact continuation. Rows carry the note identity and bounded match
/// spans; pages never duplicate and never skip (ordinal-based).
#[derive(Debug, Clone)]
pub struct SourceFindPageData {
    /// Zero-based note ordinal this page begins at.
    pub note_index: u64,
    /// Total notes with matches in the finder.
    pub note_total: u64,
    /// Match offset within the first row.
    pub match_offset: u64,
    /// Rows in ascending note order.
    pub rows: Vec<MatchRow>,
    /// Next note ordinal, when more notes remain.
    pub next_note_index: Option<u64>,
    /// Next match offset within the last row, when more matches remain.
    pub next_match_offset: Option<u64>,
}

/// One find row: a note with a page of its matches.
#[derive(Debug, Clone)]
pub struct MatchRow {
    pub content_hash: String,
    pub source_kind: crate::replace::SourceKind,
    pub contexts: Vec<crate::replace::context::MatchContext>,
    /// Note ordinal (ascending native order).
    pub ordinal: u64,
    /// Portable vault-relative path.
    pub path: String,
    /// Indexed title.
    pub title: String,
    /// Exact total matches for this note.
    pub note_matches: u64,
    /// Half-open `TextByte` spans on this page.
    pub matches: Vec<(u64, u64)>,
}

/// Errors from Session commands.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("Buffer not found: {0}")]
    BufferNotFound(PathBuf),
    #[error("Buffer already open: {0}")]
    BufferAlreadyOpen(PathBuf),
    #[error("Stale revision: expected {expected:?}, got {actual:?}")]
    StaleRevision {
        expected: Revision,
        actual: Revision,
    },
    #[error("Note not found on disk: {0}")]
    NoteNotFound(PathBuf),
    #[error("Save conflict: file changed on disk")]
    SaveConflict,
    #[error("Vault is read-only")]
    VaultReadOnly,
    #[error("Operation would exceed budget")]
    BudgetExceeded,
}

/// Event emitted by the Session.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// Buffer state changed.
    BufferStateChanged(BufferStateChanged),
    /// Vault changed.
    VaultChanged { summary: ReconcileSummary },
    /// Conflict detected.
    ConflictDetected { path: PathBuf },
    /// Recovery available.
    RecoveryAvailable { path: PathBuf },
    /// An external writer changed or deleted a note on disk.
    ExternalChangeDetected { path: PathBuf, deleted: bool },
    /// The session caught a panic in a command transition or pump turn.
    /// The session remains operable; the host decides whether to continue
    /// or restart.
    Panicked { message: String, panics_total: u64 },
}
