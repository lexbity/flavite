//! The incremental graph bridge (RFC-0004 W-B, S6, §6.5).
//!
//! [`GraphMirror`] owns the canonical saved graph view ([`SavedGraph`]) and
//! advances it by reading **only changed entities** from the typed change
//! feed ([`flavite_index::changelog`]). Every pump still sees a *complete*
//! view — the publisher's `apply_current` consumes the same full
//! [`GraphBatch`] it always did, so the dense node-record alignment
//! invariant (`feed.rs` misalignment refusal) is untouched (D7):
//! incremental *reads and splices*, complete *publications*.
//!
//! # Why the view is the state (AC-4 / NFR-2)
//!
//! `SavedGraph` fields are canonically ordered (nodes by id, resolved
//! occurrences in `(src, ord)` runs followed by the unresolved occurrence
//! section, edges sorted and deduplicated), so one source's rows occupy a
//! CONTIGUOUS region of the canonical vectors. A delta therefore replaces
//! those regions in place — element moves, not vault-wide record clones —
//! keeping synchronize + assembly at O(change + affected-run memmove +
//! unresolved-section rebuild) instead of O(vault) allocations; the
//! rebuild's dedup is linear (O(U log U)) since RFC-0005 F2 — before that
//! it re-scanned the growing node list per occurrence, an O(U²) tax on
//! every delta. The equivalence gate
//! (`tests/graph_mirror_equivalence.rs`) asserts the spliced view
//! byte-equals a fresh full read after every change, so the incremental
//! path can never silently diverge from `read_current` semantics.
//!
//! # Snapshot handoff (F1, RFC-0005 S3)
//!
//! The mirror hands pumps a cursor-versioned `Arc<SavedGraph>` snapshot
//! ([`GraphMirror::view_arc`]) so the mutex is released before overlay
//! assembly: the critical section is `synchronize` + poison/parity +
//! `view_arc` only, never `build` (FR-8, NFR-7). The snapshot is keyed by
//! the cursor — delta advances make the next call rebuild (one O(V) clone
//! per published delta window), stamp-only republishes reuse the cached
//! `Arc` (zero clone), and `force_reset` drops the slot explicitly
//! (drift repair can land at the poisoned snapshot's own version). At most
//! one snapshot slot exists at any time: resident overhead is two copies
//! of the saved view, bounded like the mirror itself (NFR-5, asserted by
//! the scale bench accounting).
//!
//! # F3 shared-field refresh (RFC-0005 S4)
//!
//! `SavedGraph`'s `saved`/`occurrences`/`metadata` are `Arc`-backed so the
//! projection builder and the snapshot share them without cloning
//! (FR-9): the per-publish `O(V)` allocation is exactly one `effective`
//! batch construction. The mirror splices owned working copies inside
//! `MirrorState` and publishes them into the shared fields lazily
//! (`MirrorState::refresh_view`) when a consumer needs a fresh view —
//! `view()` and a `view_arc` miss — so the splice path stays pure
//! `O(change)` and the keystroke/stamp-only path never refreshes (NFR-6,
//! asserted by the allocation-counting gate at 5k notes).
//!
//! # Reset policy (§6.5.2, FR-5)
//!
//! [`Synchronize::Reset`] fires on: epoch change, `cursor.generation <
//! log_floor` ([`ResetReason::BelowLogFloor`]), parity failure, service
//! start, and DB recreate. The reset path is the full consistent read
//! ([`full_saved_graph`], which reuses
//! `read_current`, the occurrence
//! scans, and the metadata scan verbatim) — correct-by-construction,
//! battle-tested, and the recovery for every drift class. A mirror whose
//! delta machinery fails mid-apply is *poisoned*, not half-trusted: the
//! next synchronize forces a full rebuild. SQLite remains the single truth
//! (§4.7): the mirror advances its cursor only after a fully successful
//! synchronize; the view is a disposable, rebuildable cache, checksummed
//! by the parity guard — a change-log consumer exactly like tantivy.
//!
//! # Parity guard (D8, §6.5.4)
//!
//! Every [`GRAPH_PARITY_GENERATIONS`] delta generations or
//! [`GRAPH_PARITY_INTERVAL`] of activity, the service re-reads a full
//! consistent snapshot and compares it against the view (nodes, edges,
//! occurrences per source, metadata per note). A mismatch is counted,
//! surfaced to the doctor, and forces a reset — detection for the entire
//! class of mirror-drift bugs, which is what makes the hot path safe to
//! splice locally instead of re-deriving globally.
//!
//! # Trust boundaries (§6.5 "How")
//!
//! An edge whose target node the view does not hold, or a stored unresolved
//! identity collision, is a change-log contract violation, not a
//! topological fact. Newly spliced rows are validated as they enter; the
//! parity guard catches anything the log lied about (inbound flips are the
//! log's job — FR-1), poisons the mirror, and the next synchronize rebuilds
//! from the full truth.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use flavite_graph::scope::NoteMetadata;
use flavite_graph::{EdgeKind, GraphBatch, GraphEdgeRecord, GraphNodeRecord, NodeId, NodeKind};
use flavite_index::changelog::{
    ChangeKind, ChangeLogRead, ChangeLogReader, ChangeRecord, ResetReason,
};
use flavite_index::types::IndexVersion;
use flavite_vault::session::Session;
use rusqlite::{Connection, OptionalExtension};

use crate::graph_projection::{LinkOccurrence, OccurrenceSource};

// ---------------------------------------------------------------------------
// Drift-guard policy (D8; locked decisions — the constructor seam tightens
// them for tests and benches, production never does).
// ---------------------------------------------------------------------------

/// Delta generations between parity checks (§6.5.4).
pub const GRAPH_PARITY_GENERATIONS: u64 = 512;

/// Maximum gap between parity checks while the mirror is active (§6.5.4:
/// "512 delta generations or 600 s of activity").
pub const GRAPH_PARITY_INTERVAL: Duration = Duration::from_secs(600);

/// Drift-guard policy for one mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParityPolicy {
    /// Delta generations before the guard must run.
    pub generations: u64,
    /// Wall-clock gap before the guard must run while the mirror is active.
    pub interval: Duration,
}

impl Default for ParityPolicy {
    fn default() -> Self {
        Self {
            generations: GRAPH_PARITY_GENERATIONS,
            interval: GRAPH_PARITY_INTERVAL,
        }
    }
}

// ---------------------------------------------------------------------------
// SavedGraph — the canonical complete saved view at one index version
// ---------------------------------------------------------------------------

/// The complete saved graph state at one exact `(epoch, generation)`, in a
/// canonical layout both producers maintain:
///
/// * the full-read pipeline ([`full_saved_graph`]) — `read_current` plus the
///   occurrence, unresolved, and metadata scans, reused verbatim; and
/// * the delta path ([`GraphMirror::synchronize`]) — per-entity point reads
///   spliced into the contiguous regions of the same canonical vectors.
///
/// So `SavedGraph` equality is a *byte-comparable canonical* comparison
/// (AC-3): notes before attachments by id (the derived [`NodeId`] order),
/// edges sorted and deduplicated, occurrences in `(src, ord)` order with
/// unresolved occurrences after resolved ones, metadata per note with
/// property values in `(key, ord)` order, unresolved nodes unique by id and
/// sorted.
///
/// # F3 sharing (RFC-0005 S4)
///
/// `saved`, `occurrences`, and `metadata` are `Arc`-backed: the mirror
/// owns the *mutable* working copies inside `MirrorState` (the splice
/// targets), and publishes them into these shared fields on demand
/// (`MirrorState::refresh_view`) so the handoff snapshot
/// ([`GraphMirror::view_arc`]) and the projection builder
/// ([`crate::graph_projection::build`]) can borrow them without cloning —
/// the per-publish cost is one owned `effective` batch construction, never
/// a per-publish copy of the vault (FR-9, NFR-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedGraph {
    /// Exact index version every field was read at.
    pub version: IndexVersion,
    /// Saved notes + attachments + resolved edges — the exact
    /// `read_current` shape, native
    /// paths decoded.
    pub saved: Arc<GraphBatch>,
    /// Unresolved target nodes derived from saved unresolved links, sorted
    /// by [`NodeId`]. Never part of [`Self::saved`] (same invariant as the
    /// pre-S6 bridge).
    pub unresolved_nodes: Vec<GraphNodeRecord>,
    /// Edges into unresolved nodes, sorted and deduplicated.
    pub unresolved_edges: Vec<GraphEdgeRecord>,
    /// Saved occurrences: the RESOLVED section first (contiguous
    /// `(src, ord)` runs, ordered by source), then the UNRESOLVED section
    /// (contiguous `(src, ord)` runs, ordered by source).
    pub occurrences: Arc<[LinkOccurrence]>,
    /// Tags + properties per note node.
    pub metadata: Arc<BTreeMap<NodeId, NoteMetadata>>,
    /// Unresolved identity guard (`blake3`-prefix id → folded key) covering
    /// the unresolved nodes of this view.
    pub unresolved_keys: BTreeMap<u64, String>,
}

impl SavedGraph {
    /// The complete batch as it enters the publisher *before* buffer
    /// overlays: saved records plus unresolved nodes, saved edges plus
    /// unresolved edges. `build` clones this and applies overlays on top —
    /// exactly where the pre-S6 bridge did. This is the **one** owned
    /// `O(V)` construction per publish (RFC-0005 §4.7): the saved base
    /// itself is shared through the `Arc` and never copied.
    #[must_use]
    pub fn effective_pre_overlay(&self) -> GraphBatch {
        let mut batch = (*self.saved).clone();
        batch.nodes.extend(self.unresolved_nodes.iter().cloned());
        batch.edges.extend(self.unresolved_edges.iter().copied());
        batch
    }
}

/// The sorted position of one node record in a batch, if present. Node ids
/// are the [`NodeId`] order (notes by id, then attachments by id), so a
/// binary search locates any record.
fn node_position(batch: &GraphBatch, id: NodeId) -> Option<usize> {
    let start = batch.nodes.partition_point(|node| node.id < id);
    batch
        .nodes
        .get(start)
        .filter(|node| node.id == id)
        .map(|_| start)
}

/// Replace or insert one node's canonical record.
fn upsert_node(batch: &mut GraphBatch, record: GraphNodeRecord) {
    match node_position(batch, record.id) {
        Some(position) => batch.nodes[position] = record,
        None => {
            let start = batch.nodes.partition_point(|node| node.id < record.id);
            batch.nodes.insert(start, record);
        }
    }
}

/// Remove one node record.
fn remove_node(batch: &mut GraphBatch, id: NodeId) {
    if let Some(position) = node_position(batch, id) {
        batch.nodes.remove(position);
    }
}

/// Replace the contiguous run of resolved edges leaving `from` (edges
/// are globally sorted by `(from, to, kind)`, so one source's edges are
/// one region).
fn splice_edge_run(
    batch: &mut GraphBatch,
    from: NodeId,
    run: impl IntoIterator<Item = GraphEdgeRecord>,
) {
    let start = batch.edges.partition_point(|edge| edge.from < from);
    let end = batch.edges.partition_point(|edge| edge.from <= from);
    batch.edges.splice(start..end, run);
}

/// The verdict of one parity comparison (§6.5.4): the version both sides
/// were read at, and bounded, human-readable findings (empty means the
/// mirror equals the full consistent read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParityOutcome {
    /// Index version the comparison ran at (mirror cursor == full-read
    /// version by construction).
    pub version: IndexVersion,
    /// Bounded mismatch samples — a drift detector, never a data pipe.
    pub findings: Vec<String>,
}

impl ParityOutcome {
    #[must_use]
    pub fn matched(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Fixed-cardinality mirror counters (§6.5.5; surfaced via
/// `GraphServiceMetrics`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MirrorStats {
    /// Successful delta synchronizations.
    pub deltas_total: u64,
    /// Full rebuilds (epoch change, floor overrun, parity failure, start).
    pub resets_total: u64,
    /// Parity comparisons executed.
    pub parity_checks_total: u64,
    /// Parity mismatches (each one forced — or will force — a rebuild).
    pub mismatches_total: u64,
    /// Deduplicated entities touched by the last delta.
    pub last_delta_entities: u64,
    /// Distinct unresolved guard nodes in the view after the last
    /// synchronize/reset — the scale `rebuild_unresolved` works over on
    /// every delta (RFC-0005 F2 telemetry: the count whose scan went from
    /// O(U²) to O(U log U)). Printed by the scale bench; never a behavior
    /// input.
    pub unresolved_targets: u64,
    /// Cold builds of the F1 handoff snapshot (`view_arc` cache misses).
    /// The steady-state identity is one per delta/reset that reaches a
    /// pump — stamp-only republishes hit the cached `Arc` and never
    /// increment it (RFC-0005 §5.2 counter table).
    pub snapshots_built_total: u64,
}

/// The outcome of one [`GraphMirror::synchronize`] step. A pump that needs
/// the complete saved state takes the [`GraphMirror::view_arc`] snapshot
/// (cursor-versioned `Arc`, RFC-0005 F1) and drops the mutex with it —
/// overlay assembly runs outside the lock; the cached snapshot makes a
/// stamp-only republish free. [`GraphMirror::view`] remains for consumers
/// that legitimately compare under the mutex (the parity guard).
#[derive(Debug)]
pub enum Synchronize {
    /// The mirror cursor already equals the current index version; the
    /// saved view is unchanged (the pump publishes nothing and continues
    /// the layout drive — exactly today's `Ok(None)` path).
    UpToDate,
    /// The mirror advanced by the feed. `reset` says the publisher must
    /// rebuild the model from the complete view (§6.5.2); `entities` is
    /// the deduplicated count of changed entities spliced.
    Delta {
        version: IndexVersion,
        entities: u64,
        reset: bool,
    },
    /// The cursor cannot be advanced by deltas; the caller must
    /// [`GraphMirror::force_reset`] — never "no changes" (§4.14).
    Reset { reason: ResetReason },
}

/// One saved unresolved link of a source note. The node identity and edge
/// are derived from `raw` by the same [`unresolved_node`] functions the full
/// scan uses, so both producers emit byte-identical records.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnresolvedOcc {
    raw: String,
    start: usize,
    end: usize,
    kind: EdgeKind,
}

// ---------------------------------------------------------------------------
// GraphMirror
// ---------------------------------------------------------------------------

/// The in-memory mirror of the saved graph, advanced by the change feed.
/// Owned by the graph service thread behind a mutex (the service pump and
/// the on-demand doctor parity are the only drivers); delta machinery is
/// single-threaded by construction.
#[derive(Debug)]
pub struct GraphMirror {
    session: Option<Arc<Session>>,
    policy: ParityPolicy,
    cursor: IndexVersion,
    state: Option<MirrorState>,
    /// RFC-0005 F1 handoff cache (§4.6): the last `Arc<SavedGraph>`
    /// snapshot, keyed by the cursor it was built at. The pump takes this
    /// handle and releases the mutex before assembling the projection, so
    /// `build` never runs under the lock (FR-8) and a stamp-only republish
    /// reuses the cached `Arc` — zero O(vault) work on the keystroke path.
    /// One slot, replaced wholesale by the mutex holder: a torn snapshot
    /// is structurally impossible (§4.11).
    handoff: Option<(IndexVersion, Arc<SavedGraph>)>,
    poisoned: bool,
    delta_generations_since_parity: u64,
    last_parity: Instant,
    stats: MirrorStats,
}

/// The complete canonical saved state plus the auxiliary per-source inputs
/// the splices need. Fields are mutated together inside one `&mut`;
/// drift (a contract-violating splice) sets [`MirrorState::drift`] and the
/// mirror poisons toward the full-truth rebuild.
///
/// # F3 ownership (RFC-0005 S4)
///
/// The view's `saved`/`occurrences`/`metadata` are shared `Arc`s (the
/// snapshot/projection face). The mirror splices owned **working copies**
/// (`saved`, `occurrences`, `metadata`) and publishes them into the view
/// via [`Self::refresh_view`] — lazily, when a consumer needs a fresh view
/// ([`GraphMirror::view`]/[`GraphMirror::view_arc`]) — so the splice path
/// stays pure `O(change)` and the per-publish path never copies the vault.
/// Resident data is ≤ 2× one saved view: one owned working generation plus
/// one shared `Arc` generation (the handoff snapshot reuses the same
/// `Arc` payloads, NFR-5).
#[derive(Debug)]
struct MirrorState {
    view: SavedGraph,
    /// Owned mutable working copy of the canonical batch (nodes/edges) the
    /// splices mutate; published into [`Self::view`] on refresh.
    saved: GraphBatch,
    /// Owned mutable working copy of the canonical occurrence vector
    /// (resolved section, then unresolved section).
    occurrences: Vec<LinkOccurrence>,
    /// Owned mutable working copy of the saved note metadata.
    metadata: BTreeMap<NodeId, NoteMetadata>,
    /// Whether [`Self::view`]'s shared fields are stale relative to the
    /// working copies (set by any splice; cleared by refresh).
    view_dirty: bool,
    /// End index of the RESOLVED occurrence section (the boundary the
    /// two-section occurrence vector is spliced against).
    resolved_occurrences: usize,
    /// Unresolved occurrences per source note, in `ord` order — the live
    /// inputs of the canonical unresolved sections.
    unresolved_by_src: BTreeMap<i64, Vec<UnresolvedOcc>>,
    /// `notes.content_hash` per source with link rows — the occurrence
    /// provenance the resolved/unresolved scans carry.
    source_hashes: BTreeMap<i64, Vec<u8>>,
    /// Monotonic unresolved identity guard (§6.5.1): entries are never
    /// removed, because it is a consistency guard, not a membership set.
    collision_ids: BTreeMap<u64, String>,
    drift: bool,
}

impl MirrorState {
    /// Publish the owned working copies into the view's shared (`Arc`)
    /// fields. One `O(V)`+`O(M)` construction per *refresh* (per delta
    /// window that reaches a pump, or per parity/test read) — never per
    /// publish: the keystroke/stamp-only path reuses the cached snapshot
    /// and never calls this (FR-9, NFR-6).
    fn refresh_view(&mut self) {
        self.view.saved = Arc::new(self.saved.clone());
        self.view.occurrences = Arc::from(self.occurrences.clone());
        self.view.metadata = Arc::new(self.metadata.clone());
        self.view_dirty = false;
    }

    /// Build the full auxiliary state from one canonical view (reset path).
    /// The incoming view already carries fresh shared payloads; the owned
    /// working copies are materialized from them once (a reset is an
    /// `O(V)` operation anyway).
    fn from_view(view: SavedGraph) -> Self {
        let resolved_occurrences = view
            .occurrences
            .iter()
            .position(|occurrence| occurrence.edge.to.kind == NodeKind::Unresolved)
            .unwrap_or(view.occurrences.len());
        Self {
            unresolved_by_src: unresolved_by_source(&view.occurrences[resolved_occurrences..]),
            resolved_occurrences,
            source_hashes: source_hashes(&view.occurrences),
            collision_ids: view.unresolved_keys.clone(),
            saved: (*view.saved).clone(),
            occurrences: Vec::from(&*view.occurrences),
            metadata: (*view.metadata).clone(),
            view,
            view_dirty: false,
            drift: false,
        }
    }

    /// Splice the deduplicated change records at version `to` into the
    /// canonical view, inside the caller's read transaction.
    fn apply_delta(
        &mut self,
        tx: &rusqlite::Transaction<'_>,
        records: &[ChangeRecord],
        to: IndexVersion,
        session: Option<&Session>,
    ) -> Result<u64, String> {
        // §4.6: consumers MUST dedupe `(kind, entity_id)` before acting,
        // and MUST process whole generations atomically — every point read
        // below observes the final state at `to`, so the spliced view is
        // exactly the generation-consistent truth regardless of how many
        // generations the window spans (R10: one synchronize per pump).
        let mut note_ids: BTreeSet<i64> = BTreeSet::new();
        let mut attachment_ids: BTreeSet<i64> = BTreeSet::new();
        let mut outgoing_ids: BTreeSet<i64> = BTreeSet::new();
        for record in records {
            match record.kind {
                ChangeKind::Note => {
                    note_ids.insert(record.entity_id);
                }
                ChangeKind::Attachment => {
                    attachment_ids.insert(record.entity_id);
                }
                ChangeKind::Outgoing => {
                    outgoing_ids.insert(record.entity_id);
                }
            }
        }
        let mut note_stmt = tx
            .prepare(NOTE_POINT_READ)
            .map_err(|error| error.to_string())?;
        let mut link_stmt = tx
            .prepare(LINKS_BY_SRC)
            .map_err(|error| error.to_string())?;
        let mut tag_stmt = tx
            .prepare(TAGS_BY_NOTE)
            .map_err(|error| error.to_string())?;
        let mut property_stmt = tx
            .prepare(PROPERTIES_BY_NOTE)
            .map_err(|error| error.to_string())?;
        let mut attachment_stmt = tx
            .prepare(ATTACHMENT_POINT_READ)
            .map_err(|error| error.to_string())?;

        // Phase 1 — point reads inside this feed transaction: rows first,
        // mutations only after every native path is decoded. Decoding goes
        // through the session's path authority (one vault-actor hop), so
        // the whole delta shares ONE hop instead of one per entity.
        let mut note_rows: BTreeMap<i64, NoteRow> = BTreeMap::new();
        for id in &note_ids {
            if let Some(row) = note_stmt
                .query_row([*id], NoteRow::from_row)
                .optional()
                .map_err(|error| error.to_string())?
            {
                note_rows.insert(*id, row);
            }
        }
        let mut attachment_rows: BTreeMap<i64, AttachmentRow> = BTreeMap::new();
        for id in &attachment_ids {
            if let Some(row) = attachment_stmt
                .query_row([*id], AttachmentRow::from_row)
                .optional()
                .map_err(|error| error.to_string())?
            {
                attachment_rows.insert(*id, row);
            }
        }
        let mut link_rows: BTreeMap<i64, Vec<LinkRow>> = BTreeMap::new();
        for id in note_ids.iter().chain(&outgoing_ids) {
            link_rows.insert(*id, read_links(&mut link_stmt, *id)?);
        }
        // Outgoing-only sources whose node the view does not hold (a flip
        // was logged but the entity row never travelled — only possible if
        // the log lied): the link JOIN proves the row exists, so adopt the
        // record for the splice. Self-healing; the parity guard validates
        // it against the full truth regardless.
        let mut heal_rows: BTreeMap<i64, NoteRow> = BTreeMap::new();
        for id in &outgoing_ids {
            if note_ids.contains(id) {
                continue;
            }
            let node = node_id_of(*id);
            if node_position(&self.saved, node).is_none()
                && !link_rows[id].is_empty()
                && let Some(row) = note_stmt
                    .query_row([*id], NoteRow::from_row)
                    .optional()
                    .map_err(|error| error.to_string())?
            {
                heal_rows.insert(*id, row);
            }
        }
        // One session hop decodes every native path this delta touches.
        let mut decoded: Vec<GraphNodeRecord> = Vec::new();
        let mut decode_index: BTreeMap<(NodeKind, i64), usize> = BTreeMap::new();
        for (id, row) in &note_rows {
            decode_index.insert((NodeKind::Note, *id), decoded.len());
            decoded.push(row.record());
        }
        for (id, row) in &heal_rows {
            decode_index.insert((NodeKind::Note, *id), decoded.len());
            decoded.push(row.record());
        }
        for (id, row) in &attachment_rows {
            decode_index.insert((NodeKind::Attachment, *id), decoded.len());
            decoded.push(row.record());
        }
        decode_records(session, &mut decoded)?;

        // Nodes this window itself brings in — valid edge targets for every
        // splice below, regardless of splice order.
        let arriving: BTreeSet<NodeId> = decode_index
            .keys()
            .map(|(kind, id)| NodeId {
                kind: *kind,
                id: node_row_id(*id),
            })
            .collect();

        // Phase 2 — splice the canonical regions. Note entity rows carry
        // record + link set + metadata; the applied note always writes its
        // own `note` row (§6.1.2), so span/raw-only link rewrites and
        // tag/property edits land here.
        for id in &note_ids {
            let node = node_id_of(*id);
            let Some(position) = decode_index.get(&(NodeKind::Note, *id)) else {
                self.remove_note(node, *id);
                continue;
            };
            upsert_node(&mut self.saved, decoded[*position].clone());
            let rows = link_rows.remove(id).unwrap_or_default();
            self.splice_source_links(*id, rows, &arriving)?;
            self.metadata.remove(&node);
            let metadata = read_note_metadata(&mut tag_stmt, &mut property_stmt, *id)?;
            if !metadata.tags.is_empty() || !metadata.properties.is_empty() {
                self.metadata.insert(node, metadata);
            }
        }
        // Attachments: the graph shows connectivity, not multiplicity, so
        // the row is the whole payload; inbound flips arrive as `outgoing`
        // rows (FR-1) and splice the referencing sources.
        for id in &attachment_ids {
            match decode_index.get(&(NodeKind::Attachment, *id)) {
                None => remove_node(&mut self.saved, attachment_id_of(*id)),
                Some(position) => upsert_node(&mut self.saved, decoded[*position].clone()),
            }
        }
        // Outgoing-only sources: splice just the link set — the record and
        // metadata did not move.
        for id in &outgoing_ids {
            if note_ids.contains(id) {
                continue;
            }
            if let Some(position) = decode_index.get(&(NodeKind::Note, *id)) {
                upsert_node(&mut self.saved, decoded[*position].clone());
            }
            let rows = link_rows.remove(id).unwrap_or_default();
            self.splice_source_links(*id, rows, &arriving)?;
        }
        // The unresolved sections are derived views of
        // [`MirrorState::unresolved_by_src`], rebuilt once per delta after
        // every node splice has landed (sources and targets may both move
        // inside one window).
        self.rebuild_unresolved();
        self.view.version = to;
        self.saved.epoch = to.epoch;
        self.saved.generation = to.generation;
        // The shared (Arc) view fields are now stale relative to the owned
        // working copies; they are refreshed lazily by `view`/`view_arc`
        // (F3, RFC-0005 S4).
        self.view_dirty = true;
        Ok(u64::try_from(
            note_ids.len()
                + attachment_ids.len()
                + outgoing_ids
                    .iter()
                    .filter(|id| !note_ids.contains(id))
                    .count(),
        )
        .unwrap_or(u64::MAX))
    }

    /// Replace one source's whole link footprint (resolved edge/occurrence
    /// runs, unresolved rows, provenance hash) with freshly read rows.
    /// `arriving` are the nodes this delta window itself will splice in —
    /// a brand-new target created earlier in the same window is known, so
    /// only rows pointing at nodes neither present nor arriving are the
    /// change-log violations the §6.5 "How" note describes.
    fn splice_source_links(
        &mut self,
        src: i64,
        rows: Vec<LinkRow>,
        arriving: &BTreeSet<NodeId>,
    ) -> Result<(), String> {
        let from = node_id_of(src);
        let source_path = node_position(&self.saved, from)
            .map(|position| self.saved.nodes[position].native_path.clone())
            .unwrap_or_default();
        let mut new_edges: BTreeSet<GraphEdgeRecord> = BTreeSet::new();
        let mut new_resolved: Vec<LinkOccurrence> = Vec::new();
        let mut new_unresolved: Vec<UnresolvedOcc> = Vec::new();
        for row in &rows {
            let kind = if row.kind == "link" {
                EdgeKind::Link
            } else {
                EdgeKind::Embed
            };
            match (row.dst_note, row.dst_att) {
                (Some(_), _) | (None, Some(_)) => {
                    let target = match (row.dst_note, row.dst_att) {
                        (Some(note), _) => node_id_of(note),
                        (_, Some(att)) => attachment_id_of(att),
                        (None, None) => continue,
                    };
                    // §6.5 "How": an edge into a node the view neither
                    // holds nor this window is bringing in is a change-log
                    // contract violation — counted, never published, drift
                    // toward the full-truth rebuild.
                    if node_position(&self.saved, target).is_none() && !arriving.contains(&target) {
                        tracing::warn!(
                            target: "flavite_api::graph_mirror",
                            src,
                            "graph mirror spliced an edge into a missing node (change-log contract violation; the next synchronize rebuilds)"
                        );
                        self.drift = true;
                    }
                    let edge = GraphEdgeRecord {
                        from,
                        to: target,
                        kind,
                    };
                    new_edges.insert(edge);
                    new_resolved.push(LinkOccurrence {
                        edge,
                        source_path: source_path.clone(),
                        source: OccurrenceSource::Saved {
                            content_hash: row.content_hash.clone(),
                        },
                        start: row.start,
                        end: row.end,
                        target_raw: row.dst_raw.clone(),
                    });
                }
                (None, None) => {
                    // §6.5.1: the same collision guard as the full scan —
                    // a stored identity collision is corruption, surfaced,
                    // never guessed past.
                    let key = flavite_syntax::text::fold_key(&row.dst_raw);
                    let hash = unresolved_id_for(&row.dst_raw);
                    if let Some(previous) = self.collision_ids.get(&hash) {
                        if previous != &key {
                            return Err(
                                "Unresolved target identity collision; edit the source".into()
                            );
                        }
                    } else {
                        self.collision_ids.insert(hash, key);
                    }
                    new_unresolved.push(UnresolvedOcc {
                        raw: row.dst_raw.clone(),
                        start: row.start,
                        end: row.end,
                        kind,
                    });
                }
            }
        }
        if let Some(hash) = rows.first().map(|row| row.content_hash.clone()) {
            self.source_hashes.insert(src, hash);
        } else {
            self.source_hashes.remove(&src);
        }
        splice_edge_run(&mut self.saved, from, new_edges);
        self.splice_resolved_run(from, new_resolved);
        if new_unresolved.is_empty() {
            self.unresolved_by_src.remove(&src);
        } else {
            self.unresolved_by_src.insert(src, new_unresolved);
        }
        Ok(())
    }

    /// Remove a note wholesale: node record, edge run, occurrence runs,
    /// unresolved rows, and metadata.
    fn remove_note(&mut self, node: NodeId, id: i64) {
        remove_node(&mut self.saved, node);
        splice_edge_run(&mut self.saved, node, []);
        self.splice_resolved_run(node, Vec::new());
        self.metadata.remove(&node);
        self.unresolved_by_src.remove(&id);
        self.source_hashes.remove(&id);
    }

    /// Replace one source's RESOLVED occurrence run inside the resolved
    /// section, keeping the section boundary exact.
    fn splice_resolved_run(&mut self, from: NodeId, run: Vec<LinkOccurrence>) {
        let boundary = self.resolved_occurrences;
        let start = self.occurrences[..boundary].partition_point(|o| o.edge.from < from);
        let end = self.occurrences[..boundary].partition_point(|o| o.edge.from <= from);
        let removed = end - start;
        let inserted = run.len();
        self.occurrences.splice(start..end, run);
        self.resolved_occurrences = boundary + inserted - removed;
    }

    /// Rebuild the canonical unresolved structures from
    /// [`Self::unresolved_by_src`]. Unresolved rows are, by graph-domain
    /// convention, the minority (ghost targets); the resolved structures —
    /// which dominate at the design bound — are spliced in place. The
    /// section rebuild is O(U log U) since RFC-0005 F2 (first-visit
    /// membership rides a seen-set; the scan it replaced re-walked
    /// `nodes` per occurrence, which was O(U²) for every delta).
    fn rebuild_unresolved(&mut self) {
        let mut nodes: Vec<GraphNodeRecord> = Vec::new();
        let mut edges: Vec<GraphEdgeRecord> = Vec::new();
        let mut keys: BTreeMap<u64, String> = BTreeMap::new();
        // F2: target ids already pushed into `nodes`. Membership via
        // `insert` (true = first visit) replaces the former
        // `!nodes.iter().any(|node| node.id.id == id)` re-scan. Push
        // order is unchanged — statement order, first spelling of a
        // target wins — and the section is re-sorted canonically at the
        // end of this function regardless, which is what makes the
        // set rewrite output-identical (FR-10; the
        // `graph_mirror_equivalence` proptest is the byte-equality
        // oracle over exactly this path).
        let mut pushed: BTreeSet<u64> = BTreeSet::new();
        let boundary = self.resolved_occurrences;
        self.occurrences.truncate(boundary);
        let unresolved = std::mem::take(&mut self.unresolved_by_src);
        for (src, list) in &unresolved {
            let Some(entry) = node_position(&self.saved, node_id_of(*src)) else {
                continue;
            };
            let from = node_id_of(*src);
            let source_path = self.saved.nodes[entry].native_path.clone();
            let content_hash = self.source_hashes.get(src).cloned().unwrap_or_default();
            for occurrence in list {
                let id = unresolved_id_for(&occurrence.raw);
                let key = flavite_syntax::text::fold_key(&occurrence.raw);
                keys.insert(id, key);
                if pushed.insert(id) {
                    nodes.push(unresolved_record(id, &occurrence.raw));
                }
                let edge = GraphEdgeRecord {
                    from,
                    to: NodeId::unresolved(id),
                    kind: occurrence.kind,
                };
                edges.push(edge);
                self.occurrences.push(LinkOccurrence {
                    edge,
                    source_path: source_path.clone(),
                    source: OccurrenceSource::Saved {
                        content_hash: content_hash.clone(),
                    },
                    start: occurrence.start,
                    end: occurrence.end,
                    target_raw: occurrence.raw.clone(),
                });
            }
        }
        self.unresolved_by_src = unresolved;
        // F2 honesty: this canonical sort is why first-visit push order
        // (statement order) is not an observable — the sections' final
        // shape depends only on membership, and membership is exactly
        // the set of targets seen in the scan.
        nodes.sort_by_key(|record| record.id);
        edges.sort();
        edges.dedup();
        self.view.unresolved_nodes = nodes;
        self.view.unresolved_edges = edges;
        self.view.unresolved_keys = keys;
    }
}

impl GraphMirror {
    /// A cold mirror: the first [`Self::synchronize`] reports
    /// [`Synchronize::Reset`] — service start is a reset (§6.5.2).
    #[must_use]
    pub fn new(session: Option<Arc<Session>>) -> Self {
        Self::with_parity_policy(session, ParityPolicy::default())
    }

    /// Measurement seam: the same mirror with a tightened drift guard
    /// (tests and benches only — production uses [`Self::new`], the same
    /// pattern as `IndexActor::with_resolver_backstop`).
    #[must_use]
    pub fn with_parity_policy(session: Option<Arc<Session>>, policy: ParityPolicy) -> Self {
        Self {
            session,
            policy,
            // Epoch 0 matches no real database (INITIAL_EPOCH is 1), so a
            // cold mirror can only ever synchronize into a Reset.
            cursor: IndexVersion::new(0, 0),
            state: None,
            handoff: None,
            poisoned: false,
            delta_generations_since_parity: 0,
            last_parity: Instant::now(),
            stats: MirrorStats::default(),
        }
    }

    #[must_use]
    pub const fn stats(&self) -> MirrorStats {
        self.stats
    }

    #[must_use]
    pub const fn cursor(&self) -> IndexVersion {
        self.cursor
    }

    /// The canonical complete saved view at the cursor, if the mirror holds
    /// a position. Used by the parity comparison and tests, which need the
    /// view *under* the mutex. Pumps that need to work outside the lock
    /// take [`Self::view_arc`] instead (RFC-0005 F1).
    ///
    /// F3 refresh (RFC-0005 S4): when a splice has dirtied the owned
    /// working copies since the last exposure, this publishes them into the
    /// view's shared `Arc` fields first, so the returned view is always
    /// current (the parity oracle compares byte-for-byte). A fresh view is
    /// returned as-is; the refresh is lazy and never runs on the
    /// keystroke/stamp-only path.
    #[must_use]
    pub fn view(&mut self) -> Option<&SavedGraph> {
        let state = self.state.as_mut()?;
        if state.view_dirty {
            state.refresh_view();
        }
        Some(&state.view)
    }

    /// The cursor-versioned `Arc` snapshot of the canonical view (F1,
    /// RFC-0005 §4.6): the caller holds the mutex, takes the handle, and
    /// drops the lock — the projection assembles from the snapshot outside
    /// the critical section (FR-8), and the doctor's parity check waits at
    /// most one synchronize/parity cycle, never an overlay pass (NFR-7).
    ///
    /// Cache discipline:
    /// - **Hit** while `handoff` is keyed at the current cursor: a free
    ///   `Arc` clone. This is the keystroke/stamp-only path — the cursor
    ///   did not move, so the saved view cannot have changed.
    /// - **Miss**: clone the owned view once, replace the slot wholesale,
    ///   count it (`snapshots_built_total`). Clone cost moves from *per
    ///   publish* to *per index delta (or reset) that reaches a pump* —
    ///   the §4.6 tradeoff, with at most one extra resident view copy
    ///   (NFR-5, asserted by the scale bench's accounting).
    ///
    /// Invalidation: a successful `apply_delta` needs none — `synchronize`
    /// only advances the cursor strictly forward within an epoch (the
    /// `UpToDate` early return proves the cursor equals the feed head;
    /// anything past it arrives as a delta with a new `to`), so the next
    /// call misses and rebuilds. Epoch change replaces `state` wholesale
    /// and `force_reset` clears the slot with it (drift repair can land at
    /// the same version — see [`Self::force_reset`]). Readers never see a
    /// torn snapshot: the slot is written only by the mutex holder and
    /// replaced in one assignment.
    ///
    /// F3 refresh: a miss first publishes the owned working copies into the
    /// view's shared `Arc` fields (`MirrorState::refresh_view`), so the
    /// snapshot carries the post-delta data — same one `O(V)` construction
    /// per delta window S3 already accepted. Cache hits (stamp-only
    /// republishes) skip the refresh entirely: the cursor has not moved,
    /// so the shared payloads are unchanged.
    #[must_use]
    pub fn view_arc(&mut self) -> Option<Arc<SavedGraph>> {
        if let Some(state) = self.state.as_mut()
            && state.view_dirty
        {
            state.refresh_view();
        }
        let view = self.state.as_ref().map(|state| &state.view)?;
        if let Some((version, snapshot)) = &self.handoff
            && *version == self.cursor
        {
            return Some(Arc::clone(snapshot));
        }
        let snapshot = Arc::new(view.clone());
        self.handoff = Some((self.cursor, Arc::clone(&snapshot)));
        self.stats.snapshots_built_total += 1;
        Some(snapshot)
    }

    /// Whether the delta machinery failed mid-apply (or a freshly spliced
    /// row violated the change-log contract): the next synchronize forces a
    /// full rebuild. The service checks this right after a delta, before
    /// publishing, so suspect output is never displayed.
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Whether the drift guard must run now (§6.5.4). Queried once per pump
    /// inside the same service loop — no dedicated thread.
    #[must_use]
    pub fn parity_due(&self, now: Instant) -> bool {
        if self.state.is_none() || self.poisoned {
            return false;
        }
        self.delta_generations_since_parity >= self.policy.generations
            || (self.delta_generations_since_parity > 0
                && now.duration_since(self.last_parity) >= self.policy.interval)
    }

    /// Advance the mirror by the change feed in ONE read transaction: meta
    /// → `Reset`/`UpToDate` fast paths, else [`ChangeLogReader`] rows, the
    /// per-entity point reads, and the splices, all on the same snapshot
    /// (§4.6 — a consumer that read the log in one transaction and the
    /// entity rows in the next could splice a torn generation).
    ///
    /// State mutates in place; any failure poisons the mirror so the next
    /// synchronize forces a full rebuild (§4.7: drop, never invert).
    ///
    /// # Errors
    /// Returns the failure text when the feed or a point read fails.
    pub fn synchronize(&mut self, conn: &Connection) -> Result<Synchronize, String> {
        if self.poisoned {
            self.force_reset(conn)?;
            return Ok(Synchronize::Delta {
                version: self.cursor,
                entities: 0,
                reset: true,
            });
        }
        let tx = conn
            .unchecked_transaction()
            .map_err(|error| error.to_string())?;
        let current = ChangeLogReader::current_cursor(&tx)?;
        if self.state.is_none() || self.cursor.epoch != current.epoch {
            drop(tx);
            return Ok(Synchronize::Reset {
                reason: ResetReason::EpochChanged,
            });
        }
        if self.cursor.generation == current.generation {
            drop(tx);
            return Ok(Synchronize::UpToDate);
        }
        if self.cursor.generation > current.generation {
            // RFC-0005 §4.9: a same-epoch cursor ahead of the head is the
            // DB-recreate shape — the pump's `vault_uuid`/inode revalidation
            // (FR-6) proves this handle is fresh, and the change log alone
            // cannot explain a rewound generation. Rebuild from the full
            // consistent read; the raw reader still refuses such cursors.
            drop(tx);
            return Ok(Synchronize::Reset {
                reason: ResetReason::Recreated,
            });
        }
        let ChangeLogRead::Delta { records, to } = ChangeLogReader::read_since(&tx, self.cursor)?
        else {
            drop(tx);
            return Ok(Synchronize::Reset {
                reason: ResetReason::BelowLogFloor,
            });
        };
        let state = self.state.as_mut().ok_or("mirror state missing")?;
        let outcome = state.apply_delta(&tx, &records, to, self.session.as_deref());
        match outcome {
            Ok(entities) => {
                tx.commit().map_err(|error| error.to_string())?;
                let drift = state.drift;
                let unresolved_targets = state.view.unresolved_nodes.len();
                let previous_generation = self.cursor.generation;
                self.cursor = to;
                self.delta_generations_since_parity = self
                    .delta_generations_since_parity
                    .saturating_add(to.generation.saturating_sub(previous_generation));
                self.stats.deltas_total += 1;
                self.stats.last_delta_entities = entities;
                self.stats.unresolved_targets =
                    u64::try_from(unresolved_targets).unwrap_or(u64::MAX);
                if drift {
                    self.stats.mismatches_total += 1;
                    self.poisoned = true;
                }
                Ok(Synchronize::Delta {
                    version: to,
                    entities,
                    reset: false,
                })
            }
            Err(error) => {
                drop(tx);
                self.poisoned = true;
                Err(error)
            }
        }
    }

    /// The §6.5.2 reset path: the full consistent read (existing functions,
    /// reused verbatim) installed as the canonical view. Afterwards the
    /// complete view is readable through [`Self::view`] or a fresh
    /// [`Self::view_arc`] snapshot.
    ///
    /// The handoff slot is dropped with the state it was built from: a
    /// repair reset can land at the very version a poisoned snapshot is
    /// keyed at (poison/parity repair with no newer commit), and the
    /// drifted bytes must never be handed to a pump again. Version-key
    /// equality alone would miss that case — `force_reset` is the one
    /// transition that must clear explicitly (see [`Self::view_arc`] for
    /// why a successful delta does not).
    ///
    /// # Errors
    /// Returns the failure text when the full read fails.
    pub fn force_reset(&mut self, conn: &Connection) -> Result<IndexVersion, String> {
        let graph = full_saved_graph(conn, self.session.as_deref())?;
        let version = graph.version;
        let unresolved_targets = graph.unresolved_nodes.len();
        self.state = Some(MirrorState::from_view(graph));
        self.handoff = None;
        self.cursor = version;
        self.poisoned = false;
        self.delta_generations_since_parity = 0;
        self.last_parity = Instant::now();
        self.stats.resets_total += 1;
        self.stats.unresolved_targets = u64::try_from(unresolved_targets).unwrap_or(u64::MAX);
        Ok(version)
    }

    /// §6.5.4 parity comparison: re-read the full consistent snapshot and
    /// compare it against the mirror view. The writer never blocks for a
    /// read-only consumer, so the guard catches up a bounded number of
    /// rounds and renders a verdict only at a version both sides share.
    /// A cold or poisoned mirror rebuilds first (the rebuild IS a consistent
    /// full read, so its verdict is matched by construction).
    ///
    /// # Errors
    /// Returns the failure text when the full read or a catch-up fails.
    pub fn parity_check(&mut self, conn: &Connection) -> Result<ParityOutcome, String> {
        if self.state.is_none() || self.poisoned {
            self.force_reset(conn)?;
        }
        for _ in 0..4 {
            let mirror_version = self.cursor;
            let full = full_saved_graph(conn, self.session.as_deref())?;
            if full.version == mirror_version {
                let findings = parity_findings(
                    &full,
                    self.view()
                        .ok_or("mirror has no assembled view to compare against")?,
                );
                self.stats.parity_checks_total += 1;
                if findings.is_empty() {
                    self.delta_generations_since_parity = 0;
                    self.last_parity = Instant::now();
                } else {
                    self.stats.mismatches_total += 1;
                }
                return Ok(ParityOutcome {
                    version: full.version,
                    findings,
                });
            }
            // The writer moved ahead of the mirror: advance, then compare
            // again at the new shared version.
            let _ = self.synchronize(conn)?;
        }
        Err("graph mirror parity could not settle against the live index".into())
    }
}

// ---------------------------------------------------------------------------
// Point-read SQL and row shapes
// ---------------------------------------------------------------------------

mod diff;
mod saved;
#[cfg(test)]
mod tests;

use saved::{
    ATTACHMENT_POINT_READ, AttachmentRow, LINKS_BY_SRC, LinkRow, NOTE_POINT_READ, NoteRow,
    PROPERTIES_BY_NOTE, TAGS_BY_NOTE, attachment_id_of, decode_records, node_id_of, node_row_id,
    read_links, read_note_metadata, source_hashes, unresolved_by_source, unresolved_id_for,
    unresolved_record,
};

pub use saved::{full_saved_graph, parity_findings};
pub(crate) use saved::{node_id_entity, unresolved_node};
