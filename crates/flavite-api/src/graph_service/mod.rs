//! Per-vault graph base service (RFC-0003 TD-12, W07, §10.1, §12.1;
//! RFC-0004 S6 incremental bridge; RFC-0005 S5 event spine).
//!
//! One service per vault, one bounded worker thread: it owns the *only*
//! database handle on the graph path, wakes on the writer-side generation
//! broadcast (RFC-0005 S1) — not on a cadence — and advances a
//! [`GraphMirror`] from the typed change feed — reading only changed
//! entities — then publishes immutable [`GraphFrame`]s the UI consumes
//! without ever waiting (D15: the frame path is an atomic pointer load).
//! The SQLite-backed feed bridge lives here — below the facade boundary,
//! never inside `flavite-graph` and never exposed as a connection handle to
//! the UI (§5.1).
//!
//! # Wake mechanics (RFC-0005 §4.1/§5.2)
//!
//! The loop waits on three independent correctness legs, none of which is
//! trusted, plus the buffer wake source (4) that only ever schedules
//! debounced work:
//!
//! 1. **Events** — every committed structural generation wakes the pump
//!    via the `GenerationWatch` (bounded(1), latest-wins). The change log
//!    stays the only correctness authority: a wake carries a *watermark*,
//!    compared against the mirror cursor; `watermark == cursor` with an
//!    unchanged buffer stamp skips the whole pump (FR-3) — no database
//!    open, no mirror lock.
//! 2. **The sweep** — a 5 s timeout wake re-checks currency against the
//!    database (one cursor meta read), never the channel: recovery for
//!    external writers (CLI on the same vault) and any dropped event.
//! 3. **The parity guard** (unchanged) — drift detection, orthogonal to
//!    staleness.
//!
//! 4. **Buffer transitions** (S6) — every stamp-relevant buffer change
//!    wakes the loop through the `BufferWatch`; the rebuild itself is
//!    trailing-edge **debounced** at 150 ms (FR-4): the first change
//!    schedules `last_change + 150 ms`, further changes move the deadline,
//!    the fire rebuilds once over the accumulated stamp. Index wakes
//!    bypass the window entirely and clear it — saves are never debounced.
//!    Continuous keystrokes can move the deadline forever; the 5 s sweep
//!    bounds the starvation by construction (§4.4's written-down policy).
//!
//! Host-initiated kicks (scope changes, tests, explicit retries) ride the
//! control channel; `Directive::Relayout` doubles as the generic wake (its
//! layout side effect is gated by the `retry_layout` flag). The §12.1 UI
//! pulse relay is retired with S6: the writer-side broadcast covers vault
//! commits and the stamp watch covers typing — no host layer kicks the
//! graph service any more.
//!
//! # Long-lived read connection (RFC-0005 §4.5/FR-6)
//!
//! One read-only connection is opened per service attempt and kept across
//! pumps, revalidated every wake against the index meta `vault_uuid`
//! (populated by the vault actor at open); mismatch or any read error drops
//! and reopens, so a stale handle never silently reads a ghost database
//! after a DB recreate. Every pump read still runs inside a short
//! transaction that ends before the pump returns.
//!
//! Publications stay *complete* (D7): the mirror emits a full [`GraphBatch`]
//! per bump and [`GraphPublisher`] still diffs consecutive complete sets, so
//! the dense node-record alignment invariant is untouched. Deletions survive
//! because the change feed logs every re-resolution flip (FR-1), and the
//! mirror's periodic parity guard (§6.5.4) rebuilds from the full consistent
//! read on any drift.
//!
//! A changed epoch (entity ids may be reused) rebuilds the model and
//! re-installs the layout worker instead of delta-feeding through the reset
//! (§4.14).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use crossbeam::channel::{Receiver, Sender, bounded};
use flavite_graph::PositionFrame;
use flavite_graph::{
    Delta, EdgeKind, GraphBatch, GraphEdgeRecord, GraphNodeRecord, GraphPublication,
    GraphPublisher, LayoutCommand, LayoutWorker, LayoutWorkerConfig, NodeId, PositionBuffer,
    RenderKey,
};
use flavite_index::GenerationWatch;
use flavite_index::types::IndexVersion;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::graph_mirror::{GraphMirror, MirrorStats, ParityOutcome, ParityPolicy, Synchronize};
use crate::graph_projection::{GraphProjection, GraphViewToken, ScopeRequest};
use crate::{FlaviteError, StoredUserState};
use flavite_vault::session::Session;
use flavite_vault::sync::MutexExt;
use std::collections::BTreeMap;

/// Sweep cadence (RFC-0005 §4.1): the recovery/external-writer leg of the
/// wake loop — never the mechanism. A quiet system wakes at 0.2 Hz, one
/// meta read per sweep (NFR-1).
pub const GRAPH_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Trailing-edge debounce window for buffer-triggered overlay rebuilds
/// (RFC-0005 §4.4/FR-4): the first stamp change schedules a rebuild at
/// `last_change + 150 ms`; further changes inside the window move the
/// deadline; the fire rebuilds once over the accumulated stamp. Index
/// commits are never debounced — they pump immediately and subsume any
/// pending window. Polling was the accidental debouncer this replaces with
/// a written-down, measured policy (AC-3).
pub const GRAPH_BUFFER_DEBOUNCE: Duration = Duration::from_millis(150);

fn workspace_layout_config() -> LayoutWorkerConfig {
    LayoutWorkerConfig {
        // Workspace dots have a 4–12 world-unit radius. The algorithm's
        // unit-scale default springs otherwise settle connected notes on top
        // of each other, making separate hits and labels impossible.
        params: flavite_graph::LayoutParams {
            repulsion: 20_000.0,
            ..Default::default()
        },
        min_step_interval: Duration::from_millis(16),
        ..LayoutWorkerConfig::default()
    }
}

/// Bounded hint queue: a saturated service coalesces into the next poll
/// rather than growing an unbounded backlog (§12.1 typed Busy).
const HINT_QUEUE_CAPACITY: usize = 8;

/// Why the service thread must wake right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Directive {
    /// Re-install the layout worker from the current publication (explicit
    /// "Retry layout" after a worker panic, §12.1 restart policy). Doubles
    /// as the generic host-initiated wake (tests, explicit kicks): the
    /// layout side effect is gated by the `retry_layout` flag, which only
    /// `GraphService::relayout` sets.
    Relayout,
    /// Force an immediate re-evaluation pump: a scope change (request or
    /// release — the pump reads `Shared::scopes` each pass) and the
    /// test/doctor kick. Never skip-able: scope changes alter output at an
    /// unchanged index version.
    Reevaluate,
    #[cfg(test)]
    Panic,
}

/// One immutable base frame: the saved-index publication plus the position
/// buffer its topology feeds. Readers pair frames by [`RenderKey`] and load
/// positions atomically — the frame hand-off never blocks either side (D15).
#[derive(Debug)]
pub struct GraphFrame {
    publication: Arc<GraphPublication>,
    positions: Arc<PositionBuffer>,
    projection: Arc<GraphProjection>,
}

impl GraphFrame {
    /// Current relationships and per-view scope results at the frame version.
    pub fn projection(&self) -> &Arc<GraphProjection> {
        &self.projection
    }

    /// The effective publication, including revisioned open-buffer replacements.
    #[must_use]
    pub fn publication(&self) -> &Arc<GraphPublication> {
        &self.publication
    }

    /// The shared position buffer. Load the newest frame; the caller keeps
    /// a consistent `Arc` even while the worker publishes underneath.
    #[must_use]
    pub fn positions(&self) -> Arc<PositionFrame> {
        self.positions.load()
    }

    /// The key every per-view component must agree with (§10.3).
    #[must_use]
    pub fn render_key(&self) -> RenderKey {
        self.publication
            .render_key()
            .with_view(self.projection.digest, 0)
    }
}

/// The honest service phase the graph view renders (§13.4 loading states).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphServiceStatus {
    /// The index cache does not exist yet; the vault is still being
    /// indexed. The graph renders a loading state, not an empty network.
    Indexing {
        /// Human-readable wait reason (redacted, never path-bearing).
        reason: String,
    },
    /// Base frames are publishing live.
    Live,
    /// The bridge failed; the last good frame remains visible and read-
    /// only (insertion stays disabled until validation is current, §10.3).
    Failed {
        /// Typed failure surface (redacted).
        error: String,
    },
}

/// Bounded fixed-cardinality counters (§13.4 metrics; no per-note labels).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphServiceMetrics {
    /// Index wakes that led to a pump (FR-2; wakes dropped by the FR-3 skip
    /// are counted in [`Self::watermark_skips_total`] instead).
    pub wakes_total: u64,
    /// Sweep (timeout-driven) pumps executed (recovery/external writers).
    pub sweeps_total: u64,
    /// Index wakes skipped because the latest advertised watermark equaled
    /// the mirror cursor and the buffer stamp was unchanged (FR-3) — zero
    /// database work and no mirror lock taken for them.
    pub watermark_skips_total: u64,
    /// Long-lived read-connection reopens (vault_uuid/inode mismatch or a
    /// revalidation read error; FR-6). The first open is not a reopen.
    pub connection_reopens_total: u64,
    /// Trailing-edge debounce deadline fires that rebuilt the overlay
    /// (RFC-0005 §4.4/§5.2, S6): one per stamp-change burst, at
    /// `last_change + 150 ms`; index wakes bypass and clear the window
    /// (never counted here).
    pub debounced_rebuilds_total: u64,
    /// Complete batches applied.
    pub batches_total: u64,
    /// Full-model rebuilds (first read and epoch changes).
    pub resets_total: u64,
    /// Stale/misaligned batches discarded without mutation.
    pub stale_dropped_total: u64,
    /// Bridge errors recorded since service start.
    pub bridge_errors_total: u64,
    /// Layout worker (re)spawns.
    pub worker_restarts_total: u64,
    /// Mirror delta synchronizations (RFC-0004 §6.5.5).
    pub mirror_deltas_total: u64,
    /// Mirror full rebuilds (epoch change, floor overrun, parity failure).
    pub mirror_resets_total: u64,
    /// Mirror parity comparisons executed.
    pub mirror_parity_checks_total: u64,
    /// Mirror parity mismatches (each forced or forces a rebuild).
    pub mirror_mismatches_total: u64,
    /// Deduplicated entities touched by the last mirror delta (last value).
    pub mirror_last_delta_entities: u64,
    /// Cold builds of the F1 handoff snapshot (RFC-0005 S3; `view_arc`
    /// cache misses — stamp-only republishes never increment this).
    pub mirror_snapshots_built_total: u64,
}

#[derive(Debug)]
struct Shared {
    frame: ArcSwapOption<GraphFrame>,
    status: std::sync::Mutex<GraphServiceStatus>,
    counters: Counters,
    scopes: std::sync::Mutex<BTreeMap<u128, ScopeRequest>>,
    retry_layout: AtomicBool,
    /// The saved-graph mirror (RFC-0004 S6). Locked by the service pump
    /// and by the on-demand doctor parity check; no lock holder ever
    /// writes the database through it. True invariant (FR-8, RFC-0005 S3):
    /// the pump's critical section is exactly `synchronize` → poison →
    /// parity-when-due → `view_arc` — the overlay assembly (`build`) runs
    /// on the `Arc<SavedGraph>` snapshot handoff **after the guard is
    /// dropped**, so a concurrent `check_mirror_parity` waits at most one
    /// synchronize (≈1 ms p99) plus, when the guard is due, one parity
    /// full read — never an overlay pass (NFR-7; proven by
    /// `doctor_parity_never_waits_behind_overlay_assembly`).
    mirror: std::sync::Mutex<GraphMirror>,
    /// RFC-0005 S1: the watch half of the writer-side generation broadcast
    /// (when the host constructed the vault with a signal). The S5 wake
    /// loop waits on its receiver; absent a watch (CLI/test pools), the
    /// loop falls back to control-channel + sweep wakes.
    index_watch: Option<Arc<GenerationWatch>>,
    /// FR-3's lock-free mirror-cursor shadow (RFC-0005 S5): the cursor and
    /// health the mutex holder last published. Written only while the
    /// mirror mutex is held, at the end of every critical section that can
    /// move the cursor (pump, `check_mirror_parity`); read by the wake loop
    /// to decide the watermark skip **without ever locking the mirror**
    /// (FR-3). `mirror_ready == false` (cold mirror, or a pump that ended
    /// poisoned/errored) makes the skip unconditionally conservative.
    mirror_cursor_epoch: AtomicU64,
    mirror_cursor_generation: AtomicU64,
    mirror_ready: AtomicBool,
}

impl Shared {
    /// Publish the mirror's cursor + health into the lock-free shadow.
    /// Call while holding the mirror mutex, after every section that could
    /// have moved the cursor (§4.11: the shadow is written by the mutex
    /// holder only, so a reader never sees it run ahead of the mirror).
    fn publish_mirror_cursor(&self, mirror: &GraphMirror) {
        let cursor = mirror.cursor();
        self.mirror_cursor_epoch
            .store(cursor.epoch, Ordering::Relaxed);
        self.mirror_cursor_generation
            .store(cursor.generation, Ordering::Relaxed);
        self.mirror_ready
            .store(!mirror.is_poisoned(), Ordering::Release);
    }

    /// Whether the shadowed cursor equals `version` exactly (epoch included
    /// — §4.9: any epoch mismatch never skips).
    fn cursor_matches(&self, version: IndexVersion) -> bool {
        self.mirror_cursor_generation.load(Ordering::Relaxed) == version.generation
            && self.mirror_cursor_epoch.load(Ordering::Relaxed) == version.epoch
    }
}

#[derive(Debug, Default)]
struct Counters {
    wakes: AtomicU64,
    sweeps: AtomicU64,
    watermark_skips: AtomicU64,
    connection_reopens: AtomicU64,
    /// RFC-0005 §5.2/§4.4 (S6): stamp-rebuild pumps driven by the
    /// trailing-edge debounce deadline firing. Index/sweep/host-kick pumps
    /// subsume the window and are counted in their own terms.
    debounced_rebuilds: AtomicU64,
    batches: AtomicU64,
    resets: AtomicU64,
    stale_dropped: AtomicU64,
    bridge_errors: AtomicU64,
    worker_restarts: AtomicU64,
    mirror_deltas: AtomicU64,
    mirror_resets: AtomicU64,
    mirror_parity_checks: AtomicU64,
    mirror_mismatches: AtomicU64,
    mirror_last_delta_entities: AtomicU64,
    mirror_snapshots_built: AtomicU64,
}

impl Counters {
    /// Publish one fixed-cardinality mirror counter set (§6.5.5). Called by
    /// whoever last drove the mirror (the pump or the doctor check) so the
    /// metrics always reflect the freshest mirror verdict.
    fn publish_mirror(&self, stats: MirrorStats) {
        self.mirror_deltas
            .store(stats.deltas_total, Ordering::Relaxed);
        self.mirror_resets
            .store(stats.resets_total, Ordering::Relaxed);
        self.mirror_parity_checks
            .store(stats.parity_checks_total, Ordering::Relaxed);
        self.mirror_mismatches
            .store(stats.mismatches_total, Ordering::Relaxed);
        self.mirror_last_delta_entities
            .store(stats.last_delta_entities, Ordering::Relaxed);
        self.mirror_snapshots_built
            .store(stats.snapshots_built_total, Ordering::Relaxed);
    }
}

/// The graph base service for one vault.
///
/// Dropping the last handle (or calling [`Self::shutdown`]) stops the
/// service thread promptly; the thread releases its database connection and
/// shuts its layout worker down on exit.
#[derive(Debug)]
pub struct GraphService {
    shared: Arc<Shared>,
    hints: Sender<Directive>,
    stop: Arc<AtomicBool>,
    /// Wake the wake-loop select on shutdown (the select cannot wait on the
    /// atomic alone).
    stop_tx: Sender<()>,
    db_path: PathBuf,
    thread: std::sync::Mutex<Option<thread::JoinHandle<()>>>,
}

impl GraphService {
    /// Start the service against the vault's cache database path.
    ///
    /// A missing database file is a normal wait state (vault not yet
    /// reconciled): status stays [`GraphServiceStatus::Indexing`] and every
    /// poll retries, so the graph becomes live the moment the index exists
    /// — no startup race in the host.
    #[must_use]
    pub fn start(db_path: PathBuf) -> Arc<Self> {
        Self::start_with_session(db_path, None)
    }

    pub(crate) fn start_with_session(db_path: PathBuf, session: Option<Arc<Session>>) -> Arc<Self> {
        Self::start_with_policy(db_path, session, ParityPolicy::default(), None)
    }

    /// RFC-0005 S1 seam: start the service holding the generation broadcast's
    /// watch. The S5 wake loop is its consumer.
    pub(crate) fn start_with_index_watch(
        db_path: PathBuf,
        session: Option<Arc<Session>>,
        index_watch: Option<Arc<GenerationWatch>>,
    ) -> Arc<Self> {
        Self::start_with_policy(db_path, session, ParityPolicy::default(), index_watch)
    }

    /// Test/bench seam: same service with a tightened mirror drift guard
    /// (RFC-0004 §6.5.4 intervals stay fixed in production).
    #[doc(hidden)]
    #[must_use]
    pub fn start_with_parity_policy(
        db_path: PathBuf,
        session: Option<Arc<Session>>,
        policy: ParityPolicy,
    ) -> Arc<Self> {
        Self::start_with_policy(db_path, session, policy, None)
    }

    /// Test/bench seam: [`Self::start_with_parity_policy`] with the
    /// generation watch (RFC-0005 S5 event-loop tests).
    #[doc(hidden)]
    #[must_use]
    pub fn start_with_parity_policy_and_watch(
        db_path: PathBuf,
        session: Option<Arc<Session>>,
        policy: ParityPolicy,
        index_watch: Option<Arc<GenerationWatch>>,
    ) -> Arc<Self> {
        Self::start_with_policy(db_path, session, policy, index_watch)
    }

    fn start_with_policy(
        db_path: PathBuf,
        session: Option<Arc<Session>>,
        policy: ParityPolicy,
        index_watch: Option<Arc<GenerationWatch>>,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            frame: ArcSwapOption::empty(),
            status: std::sync::Mutex::new(GraphServiceStatus::Indexing {
                reason: "waiting for the index cache".into(),
            }),
            counters: Counters::default(),
            scopes: std::sync::Mutex::new(BTreeMap::new()),
            retry_layout: AtomicBool::new(false),
            mirror: std::sync::Mutex::new(GraphMirror::with_parity_policy(session.clone(), policy)),
            index_watch,
            // FR-3 shadow: cold cursor (0, 0) matches no advertised
            // generation and `mirror_ready == false` blocks the skip until
            // the first successful pump publishes the real cursor.
            mirror_cursor_epoch: AtomicU64::new(0),
            mirror_cursor_generation: AtomicU64::new(0),
            mirror_ready: AtomicBool::new(false),
        });
        let (hints, hint_rx) = bounded::<Directive>(HINT_QUEUE_CAPACITY);
        let (stop_tx, stop_rx) = bounded::<()>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let thread_db = db_path.clone();
        let spawned = thread::Builder::new()
            .name("flavite-graph-feed".into())
            .spawn(move || {
                run_service(
                    &thread_db,
                    &thread_shared,
                    &hint_rx,
                    &stop_rx,
                    &thread_stop,
                    session.as_ref(),
                )
            });
        let thread = match spawned {
            Ok(handle) => Some(handle),
            Err(_) => {
                // A thread-spawn failure is a typed unavailable service,
                // never a panic carried into the host constructor.
                set_status(
                    &shared,
                    GraphServiceStatus::Failed {
                        error: "graph feed worker could not start".into(),
                    },
                );
                None
            }
        };
        Arc::new(Self {
            shared,
            hints,
            stop,
            stop_tx,
            db_path,
            thread: std::sync::Mutex::new(thread),
        })
    }

    /// Register or replace a bounded view scope. A late request cannot regress
    /// an incarnation or sequence; the worker publishes the same token.
    pub fn request_scope(&self, request: ScopeRequest) -> Result<(), &'static str> {
        request.scope.validate()?;
        let mut scopes = self.shared.scopes.lock_recovering();
        if let Some(old) = scopes.get(&request.token.tab) {
            if (old.token.incarnation, old.token.sequence)
                > (request.token.incarnation, request.token.sequence)
            {
                return Err("Superseded graph scope");
            }
            if old.token == request.token {
                return if old == &request {
                    Ok(())
                } else {
                    Err("Scope token reused with different parameters")
                };
            }
        }
        if !scopes.contains_key(&request.token.tab) && scopes.len() >= 128 {
            return Err("Graph scopes busy");
        }
        scopes.insert(request.token.tab, request);
        drop(scopes);
        self.reevaluate();
        Ok(())
    }

    pub fn release_scope(&self, tab: u128) {
        self.shared.scopes.lock_recovering().remove(&tab);
    }

    /// The newest base frame, if any has been published.
    #[must_use]
    pub fn frame(&self) -> Option<Arc<GraphFrame>> {
        self.shared.frame.load_full()
    }

    /// Current service status (drives honest loading/error states).
    #[must_use]
    pub fn status(&self) -> GraphServiceStatus {
        self.shared.status.lock_recovering().clone()
    }

    /// Fixed-cardinality counters for diagnostics (§13.4).
    #[must_use]
    pub fn metrics(&self) -> GraphServiceMetrics {
        let counters = &self.shared.counters;
        GraphServiceMetrics {
            wakes_total: counters.wakes.load(Ordering::Relaxed),
            sweeps_total: counters.sweeps.load(Ordering::Relaxed),
            watermark_skips_total: counters.watermark_skips.load(Ordering::Relaxed),
            connection_reopens_total: counters.connection_reopens.load(Ordering::Relaxed),
            debounced_rebuilds_total: counters.debounced_rebuilds.load(Ordering::Relaxed),
            batches_total: counters.batches.load(Ordering::Relaxed),
            resets_total: counters.resets.load(Ordering::Relaxed),
            stale_dropped_total: counters.stale_dropped.load(Ordering::Relaxed),
            bridge_errors_total: counters.bridge_errors.load(Ordering::Relaxed),
            worker_restarts_total: counters.worker_restarts.load(Ordering::Relaxed),
            mirror_deltas_total: counters.mirror_deltas.load(Ordering::Relaxed),
            mirror_resets_total: counters.mirror_resets.load(Ordering::Relaxed),
            mirror_parity_checks_total: counters.mirror_parity_checks.load(Ordering::Relaxed),
            mirror_mismatches_total: counters.mirror_mismatches.load(Ordering::Relaxed),
            mirror_last_delta_entities: counters.mirror_last_delta_entities.load(Ordering::Relaxed),
            mirror_snapshots_built_total: counters.mirror_snapshots_built.load(Ordering::Relaxed),
        }
    }

    /// On-demand read-only mirror parity (RFC-0004 §6.5.4, doctor
    /// `graph-mirror-parity`): lock the mirror, advance it to the current
    /// index version if the pump has not yet, and compare against a fresh
    /// full consistent read. This never writes and never forces a rebuild —
    /// the service's own scheduled guard does that; findings are returned
    /// for the doctor to surface.
    ///
    /// # Errors
    /// Returns the failure text when the full read or a catch-up fails.
    pub fn check_mirror_parity(&self, conn: &Connection) -> Result<ParityOutcome, String> {
        let mut mirror = self.shared.mirror.lock_recovering();
        let outcome = mirror.parity_check(conn);
        self.shared.counters.publish_mirror(mirror.stats());
        // The parity check may catch the mirror up (bounded synchronize) —
        // publish the cursor shadow so a following index wake can skip
        // against the freshest cursor without touching the mutex (FR-3).
        self.shared.publish_mirror_cursor(&mirror);
        outcome
    }

    /// Force an immediate re-evaluation pump: scope registrations, the
    /// doctor's parity kick, and tests. Sends a control wake; the
    /// retry-layout flag is untouched, so no layout reinstall happens.
    /// Never skip-able — scope changes alter output at an unchanged index
    /// version. The §12.1 UI pulse relay is fully retired (RFC-0005 S5/S6):
    /// vault commits reach this service through the generation broadcast,
    /// buffer transitions through the stamp watch — this call remains only
    /// the control-channel host kick that RFC-0005 §8 keeps by contract.
    pub fn reevaluate(&self) {
        let _ = self.hints.try_send(Directive::Reevaluate);
    }

    /// Re-install the layout worker from the current publication (worker
    /// panic recovery and the explicit "Retry layout" control).
    pub fn relayout(&self) {
        self.shared.retry_layout.store(true, Ordering::Release);
        let _ = self.hints.try_send(Directive::Relayout);
    }

    /// The database path this service reads (diagnostics only; no handle
    /// ever escapes).
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Ask the thread to stop and join it. Idempotent.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.stop_tx.try_send(());
        if let Some(handle) = self.thread.lock_recovering().take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GraphService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.stop_tx.try_send(());
        // The thread is joined opportunistically by `shutdown`; dropping
        // without an explicit join still ends it promptly.
    }
}

mod facade;
mod layout_state;
#[cfg(test)]
mod tests;
mod worker;

use layout_state::set_status;
use worker::run_service;

pub(crate) use layout_state::read_current;
